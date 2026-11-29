---
type: Decision
title: Brake profiles aim at the red zone, not the yellow one
description: The brake has a threshold of its own, apart from the pressure gate, and named profiles set both with the memory budget; the default, balanced, freezes when pressure-driven swap starts, so the Mac may work in yellow but should stay out of red.
status: stable
date: 2026-11-29
tags:
- brake
- pressure gate
- profile
- config
sources:
- resource: https://github.com/alvistar/maq/issues/14
- resource: https://github.com/alvistar/maq/issues/4#issuecomment-7252669770
code_refs:
- src/config.rs
- src/queue.rs
- src/cli.rs
last_updated: 2026-11-29
---

# Brake profiles aim at the red zone, not the yellow one

## Context and Problem Statement

Until 2026-11-29 one ratio closed the pressure gate and triggered a freeze, so the brake acted as soon
as macOS turned yellow (warning). The owner wants the Mac kept out of red (critical), not out of
yellow: a yellow Mac still works, a red one stalls. The first load test showed that nc/c falls from
above 1.0 to 0.67 in one or two seconds on a 48 GiB Mac, so the brake's averaging window matters as
much as its ratio.

## Considered Options

- One ratio for gate and brake, lowered in the config — lost: admission would then start jobs deep into yellow, closer to red.
- Wait for usage traces before changing anything ([guardrails#19](https://github.com/alvistar/guardrails/issues/19)) — lost: the owner already knows the zone to avoid.
- A gate threshold and a brake threshold, with named profiles and per-key overrides — chosen.
- A profile per job (`maq run --profile`) — lost: the thresholds are global, and two jobs with different profiles would need a rule to reconcile them.

## Decision Outcome

Chosen option: two thresholds and three profiles (`cautious`, `balanced`, `packed`), `balanced` by
default, chosen with the `profile` key or `maq daemon --profile`. Each profile also sets the memory
budget: the second balanced load test showed a 50 % budget stopping admission with the Mac still green,
so the budget grows with the profile and the gate and the brake do the protecting. A third run then
showed the gate itself closing on single one-second dips while the Mac stayed green, so the gate, like
the brake, closes on an average over a window the profile sets. Admission stays cautious because
waiting costs little; the brake waits for the point where macOS starts pressure-driven swap. The
values each profile sets are in the table `Profile::thresholds` returns and in `SPEC.md` §12.

### Consequences

- `cautious` keeps a one-second gate window: a single low sample closes the gate, as before the profiles.
- The values of `balanced` and `packed` are estimates until a load test shows each one keeps nc/c above
  the red line; record those runs on issue 14 and in the [load-test playbook](/playbooks/load-test-the-brake.md).
- Brake tests written before the profiles run under `Config::cautious()`, the thresholds they were
  written against; a new brake test states its profile.
- A key written in the config always wins over the profile, so a user who tuned `gate_close_ratio`
  keeps that value whatever the profile.

### Confirmation

`freeze_ratio` must stay below `gate_open_ratio`, or a job resumed above the reopen ratio could be
frozen again at once; `Config::parse` refuses such a config at startup.

## Related

- [architecture](/architecture/architecture.md) — the brake and the pressure gate this decision tunes
- [read-macos-memory-counters](/playbooks/read-macos-memory-counters.md) — what nc/c and the levels mean
