# maq

`maq` (memory-aware queuer) is a machine-wide queue for long commands on one Mac: it admits each job by
its declared memory and the Mac's memory pressure, freezes the newest jobs under pressure, and kills one
only at the cliff. The spec is `SPEC.md`; its decisions come from the wayfinder map in
`alvistar/guardrails` (issue 3). macOS on Apple Silicon only.

## Check command

`mise exec -- prek run --all-files && mise exec -- prek run --all-files --hook-stage manual`: the hooks,
then clippy, the tests, cargo-deny, cargo-machete and osv-scanner, the same two runs as the CI job.

## Agent skills

### Issue tracker

Issues live in GitHub Issues of `alvistar/maq`, through the `gh` CLI. See `docs/agents/issue-tracker.md`.

### Triage labels

The five default triage labels, each named after its role. See `docs/agents/triage-labels.md`.

### Domain docs

Single-context: one `GLOSSARY.md` and `docs/adr/` at the repo root, created when needed. See `docs/agents/domain.md`.
