---
type: Playbook
title: "Read the macOS memory counters maq depends on"
description: "Which call gives nc/c, the pressure level, a job's footprint and the cliff counters, and the traps measured in each on macOS 26."
tags:
- macos
- memory
- footprint
- pressure
- compressor
- swap
sources: []
code_refs:
- src/ffi.rs
- src/daemon.rs
- tests/run_daemon.rs
last_updated: 2026-11-28
stale_after: 2027-05-28
---

# Read the macOS memory counters maq depends on

## Context
Every maq decision rests on a few XNU counters whose meaning is easy to get wrong; the research that measured them lives in `alvistar/guardrails` ([signal](https://github.com/alvistar/guardrails/issues/4), [real tla run](https://github.com/alvistar/guardrails/issues/6), [cliff signal](https://github.com/alvistar/guardrails/issues/18)).

## Steps
1. nc/c: non-compressed available pages over compressor pages, from `host_statistics64`. macOS warns at nc/c < 1.0 and swaps under pressure below 0.67.
2. Pressure level: `sysctl kern.memorystatus_vm_pressure_level` (1, 2, 4).
3. Footprint of a job: `proc_listpids` by pgid, then `proc_pid_rusage` → `ri_phys_footprint`, summed. On 2026-11-28 it read all 1099 processes in 3 ms.
4. Cliff: `vm.compressor.segment.total`/`.limit`, `vm.compressor_segment_pages_compressed`/`_limit`, `vm.swapusage`, free disk on `/System/Volumes/VM`.

## Gotchas
- The pressure level holds 2 for minutes after memory frees (it returns to 1 only at nc > 1.5 c): never resume or reopen admission on the level.
- `phys_footprint` counts compressed pages at full size: it cannot size the budget from processes outside the queue.
- RSS misses a JVM's real peak: use footprint.
- The `footprint` tool costs about 26 ms per call: use `proc_pid_rusage`.
- The pressure level is not a cliff signal: it ignores swap.
- Darwin's `host_statistics64` free count already includes speculative pages. The `vm_stat`
  displayed free count excludes them, so add speculative pages only on the `vm_stat` side.
- Convert the `proc_pid_rusage` CPU times using the Mach timebase. Raw Mach ticks understate
  elapsed CPU seconds on Apple Silicon.
- `getpgid` omits unreaped children. The BSD short info flavor of `proc_pidinfo` verifies their
  group membership so their CPU time still contributes while their footprint does not.

## Verify
Start a development daemon on a short private `MAQ_SOCKET` and watch its stderr as a job runs.
Pair each `maq: pressure` line with an immediate one-shot `vm_stat`. Divide the sum of its free,
active, inactive and speculative pages by “Pages occupied by compressor”. Compare the page counts
and the ratio. The two reads are separate and can differ as other processes run. A zero compressor
count yields an infinite ratio.

On 2026-11-28 an Apple Silicon Mac running macOS 26.6.2 held a 384 MiB allocation for 8 seconds
through `maq run`. Ten paired reads before and during the load differed by at most 0.023% in nc/c.
One loaded pair was 10.100728 from maq and 10.100617 from `vm_stat`. This check needs a running job
and a live Mac, with no need to drive it into pressure.

## Debug
Admission stays closed while memory looks free → check nc/c, not the level.

## Related
- [architecture](/architecture/architecture.md) — where the tick reads these values
