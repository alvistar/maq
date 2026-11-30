---
type: Decision
title: clap parses the command line and confique layers config.toml
description: The hand-written parser and the TOML-table profile merge gave way to clap derive and confique layers, so new options and keys (the log settings first) get help, defaults and precedence from one place; unknown keys still fail startup.
status: stable
date: 2026-11-30
tags:
- cli
- config
- profile
- dependencies
sources:
- resource: ../../docs/research/2026-11-30-rust-layered-config-crates.md
code_refs:
- src/cli.rs
- src/config.rs
- src/main.rs
last_updated: 2026-11-30
stale_after: 2027-05-30
---

# clap parses the command line and confique layers config.toml

## Context and Problem Statement
The log settings of [#18](https://github.com/alvistar/maq/issues/18) add five keys and a `--log` option whose value must win over its key. The hand parser in `src/cli.rs` had no help, and the profile merge injected values into a TOML table before serde, which lost line numbers. The owner asked for a layered library before adding the keys (2026-11-30).
## Considered Options
- Keep the hand parser and merge — one line per new option, but no help and no layer model for the next keys.
- figment — no release since 2024-05, pulls a second `toml` stack, an `MAQ_` prefix reads `MAQ_JOB` and `MAQ_SOCKET` as unknown keys, and errors lose the line.
- config-rs — no env key filter and errors name only the key.
- clap derive + confique: env variables are opt-in per field, it shares maq's `toml` 1, and a scratchpad probe showed profiles fit and typos are caught (research addendum).
## Decision Outcome
Chosen option: clap + confique, because they meet both requirements the probe checked: profiles as a layer and unknown keys rejected.
### Consequences
- Usage errors keep exit 125 and the `maq:` prefix only because `main` maps clap's error itself; clap's own exit code is 2, which would collide with a command's exit code under `maq run`.
- The file is deserialized with `toml` directly into the generated layer, not through confique's file source: maq keeps its 64 KiB read limit and toml's line-and-column errors. A confique error prints its detail only in alternate form (`{:#}`).
- The profile layer sits under the file, so the file has to be read once alone to learn the profile before the layers merge.
- No key reads an environment variable: under the LaunchAgent the daemon does not see the user's shell.
- clap adds its crates to the binary: about 390 KB stripped in the research probe of 2026-11-30.
### Confirmation
`#[config(layer_attr(serde(deny_unknown_fields)))]` on `Config` keeps a misspelled key fatal; without it confique ignores the key and the profile's value silently applies. The tests `a_bad_key_or_value_names_its_line_and_column` and `invalid_config_fails_before_binding_the_socket` fail if it goes.

## Related
- [brake profiles aim at the red zone](/decisions/brake-profiles-aim-at-the-red-zone.md) — the profiles this layer order preserves
- [state](/project/state.md) — where the CLI and config are tracked
