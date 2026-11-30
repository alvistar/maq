# Changelog

All notable changes to maq will be documented in this file.

The format follows [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and maq uses [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.2.0] - 2026-11-30

### Added

- `config.toml` keys for the daemon's log: `log_file`, `log_max_size`, `log_ring`, `log_snapshot_interval` and `log_arm_compressor_ratio`. `maq service install --log <path>` wins over `log_file`; `maq daemon --log <path>` is what the plist passes.
- When `maq service install` moves the log, or on `maq service uninstall`, maq asks on a terminal before deleting the old log and its `.1`; without a terminal they stay. `--purge` deletes them without asking.

### Changed

- `maq --help`, `maq <command> --help` and `maq --version` print to stdout and exit 0; a usage error still exits 125 with every line prefixed `maq:`, now with clap's reason and usage. An unknown `--profile` is a usage error.
- An error in `config.toml` names its line and column. An invalid `profile` key fails startup even when `--profile` overrides it.

### Fixed

- Under the LaunchAgent the daemon's log, startup errors included, now reaches `~/Library/Logs/maq/daemon.log` instead of being discarded. Each line carries a UTC time; a calm Mac gets a snapshot a minute, and every tick is written while memory is under strain, with the 30 seconds before it. The file is capped at 20 MiB plus `daemon.log.1`. `maq service install` reloads a changed plist (#18).

## [0.1.0] - 2026-11-29

### Added

- Apple Silicon release packaging and Homebrew formula generation.
- The release workflow checks the pushed tag and Cargo version against `VERSION` before planning. Matching publication retries are safe, and an older retry cannot downgrade the Homebrew tap.
- `maq run` waits for a memory-budget grant from the local daemon, forwards signals, and returns the command's exit code. `maq status` lists queue jobs and their reservations in text or JSON.
- Admission accounts for measured job footprints and pauses new grants while the pressure gate is closed. `maq status` shows footprints, JSON status includes CPU seconds, and `maq run` reports peaks above the memory request. The daemon logs memory pressure and changes in the cliff counters on each tick.
- Under memory pressure, the brake freezes the newest eligible queue job and holds its reservation. Frozen jobs with connected owners resume in start order before admission, with a longer calm period after repeated freezes. Signals sent to `maq run` thaw a frozen command so it can exit.
- Near the compressor or swap cliff, maq kills one eligible queue job with a live owner and protects the oldest running job with a live owner. Maq retries at the head of the queue after the process group exits. A second cliff kill exits 137.
- A brake or cliff action that its `maq run` does not acknowledge within one tick expires: the daemon drops that client as a lost one, keeps its job's reservation and goes on with the other jobs. After an expired kill, the cliff waits until that job's owner returns or its group ends.
- Profiles choose how close to the red zone maq lets the Mac go: `cautious` brakes as soon as macOS turns yellow, `balanced` (the default) when pressure-driven swap starts, `packed` admits more and brakes just above red. Each profile also sets the memory budget: 50 %, 75 % and 90 % of physical RAM. The pressure gate closes on the average of nc/c over the profile's `gate_close_window`, so a one-second dip no longer stops admission. Set `profile` in `config.toml` or pass `maq daemon --profile <name>`; the brake's own `freeze_ratio` key and any threshold written in the config override the profile.
- Maq restores running and waiting jobs after a daemon restart, preserves queue order, and reserves memory for process groups that are still alive. `maq service` installs and uninstalls a user LaunchAgent. The daemon reads `config.toml` at startup and accepts the previous wire protocol.
