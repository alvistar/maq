---
type: Playbook
title: regenerate-release-workflow
description: Regenerate the dist workflow while keeping the version gate ahead of release planning.
tags:
- release
- Homebrew
- CI
sources: []
code_refs:
- .github/patches/release-version-gate.patch
- .github/scripts/check-release-version.sh
- .github/workflows/release.yml
- dist-workspace.toml
- tests/test_release_scaffold.py
last_updated: 2026-11-28
---

# Regenerate the release workflow

## Context

Dist's host job permits skipped build jobs. A failing custom plan job can skip the builds while the host still sees a successful plan. Keep the version check in the plan job itself, before dist interprets the pushed tag. Preserve the asset and retry checks at their publication boundaries. The local patch also keeps the generated shell steps compatible with actionlint.

## Steps

Use the dist version pinned in `dist-workspace.toml`. Temporarily remove the CI exception from that file, run `dist generate --mode ci`, then restore the exception and run `git apply .github/patches/release-version-gate.patch`. On 2026-11-28, generation and patching took 0.42 s in a local Apple Silicon checkout.

## Gotchas

- `error: .github/workflows/release.yml: patch does not apply` can mean the patch is already present. Run `git apply -R --check .github/patches/release-version-gate.patch` to confirm. If it fails on freshly generated output after a dist upgrade, update the patch and trace the job conditions through hosting and tap publication.
- Cargo requires a version in its manifest. When cutting a release, take the version from `VERSION` and keep the Cargo manifest and lockfile in sync. `bash .github/scripts/check-release-version.sh && dist plan` checks the mirror before previewing the release.

## Verify

On Apple Silicon, run `python3 tests/test_release_scaffold.py` with dist on `PATH`. The test checks the generated workflow's gate and exercises the local build without publishing. Run the guardrails hooks to lint the generated YAML and shell steps.

## Related

- [state-evidence](/project/state-evidence.md) — the observed local result and work owed before publication
- [homebrew-tap-advances](/decisions/homebrew-tap-advances.md) — the retry policy the workflow must preserve
