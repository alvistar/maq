---
type: Decision
title: The Homebrew tap advances with stable releases
description: A delayed release retry preserves the newest stable formula, and replaying a completed publication verifies what is already there.
status: stable
date: 2026-11-28
tags:
- release
- Homebrew
- retry
sources: []
code_refs:
- .github/workflows/release.yml
- tests/test_release_scaffold.py
last_updated: 2026-11-28
---

# The Homebrew tap advances with stable releases

## Context and Problem Statement

The tap formula is what a new Homebrew installation resolves. A delayed retry can check out a tap that already contains a newer formula. A retry can also follow a successful publication whose response was lost.

## Considered Options

- Unconditionally replace the formula on retry. A stale job can overwrite the newer formula even with a fast-forward push.
- Skip publication whenever a version already exists. This can hide different release assets or a different formula for the same version.
- Advance the tap on a newer stable release and verify matching content on an exact retry.

## Decision Outcome

The release workflow is the tap writer. It preserves newer tap versions and treats a matching publication as already complete.

### Consequences

A regular release job refuses a downgrade. Deliberate rollback requires a separate procedure. Concurrent tap updates rely on Git's fast-forward check, followed by a fresh checkout on retry.

### Confirmation

The release scaffold tests retry GitHub publication and tap updates with matching, differing and stale inputs through the workflow steps.

## Related

- [regenerate-release-workflow](/playbooks/regenerate-release-workflow.md) — the workflow patch carrying these checks
