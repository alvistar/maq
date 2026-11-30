# macOS unified log and Rust logging crates for the maq daemon

Checked 2026-11-29 on macOS 26.6.2 (25G83). Context: alvistar/maq#18.

## Summary and recommendation

- **The unified log cannot hold weeks of history for a third-party agent.** Only default, error and fault entries reach disk, retention is not guaranteed, and raising persistence needs root. Here the oldest persistent file is 16 hours old.
- **No crate removes the hard parts.** The ring, the armed policy, gap counting and the startup error path stay custom; a crate replaces only the size cap (about 30 lines).
- **Recommendation: keep option 1 as decided on #18** (StandardErrorPath plus in-place `ftruncate` past 20 MB, hand-written, no new dependency). If we later want a crate, the smallest credible one is `file-rotate` (2 dependencies), not the `tracing` stack. `tracing-appender` cannot rotate by size.

## 1. The unified log from Rust

`os_log_with_type` is a C macro. It calls `_os_log_impl` with a buffer that the compiler encodes from the format string, and the header calls `_os_log_impl` an "internal function" (`$(xcrun --show-sdk-path)/usr/include/os/log.h`, lines 202 and 450-459). So a Rust crate either compiles a C shim with `cc`, or it rebuilds that encoding itself.

| Crate | How it calls os_log | Subsystem/category | Dynamic strings | Notes |
|---|---|---|---|---|
| `oslog` 0.2.0 | `cc` shim `wrapper.c`: `os_log_with_type(log, type, "%{public}s", msg)` | yes, `os_log_create`; `log` facade maps target to category | public, fixed in the shim | 5 levels. Deps: `log`, `dashmap` (feature `logger`), `cc` at build. Last release 2022-02-17. MIT |
| `tracing-oslog` 0.3.0 | same `cc` shim with `%{public}s`, bindgen bindings checked in | yes, `OsLogger::new(subsystem, category)` | public | A `tracing` layer. TRACE→debug, DEBUG→info, INFO→default, WARN→error, ERROR→fault. Each span becomes an `os_activity`. Last release 2025-05-29. Zlib |
| `objc2-os-log` 0.3.2 | binds the **OSLog framework** (`OSLogStore`, `OSLogEntry`): reading, not writing | n/a | n/a | Not an emitter. Zlib/Apache-2.0/MIT |
| `apple-sys` 0.3.0 | bindgen at build time from the local SDK; its feature `OSLog` is the framework | n/a | n/a | Cannot expand the `os_log` macro (unverified by build; follows from the header) |

Both emitters need Xcode or its command line tools for the `cc` step (`build.rs`). `man os_log` says dynamic strings are private by default; a probe confirmed it (`log emit` without `--public` shows `<private>`). Both crates hard-code `%{public}s`, so maq lines stay readable.

Trap in `tracing-oslog` (`src/logger.rs:29, 103`): span names with their fields go into a global `HashMap` that never shrinks, so a span per tick with changing fields grows memory without bound. Messages over 1024 encoded bytes are truncated (`man 5 os_log`).

**Most credible:** `tracing-oslog` for a `tracing` setup (3.9 M downloads, released 2025), `oslog` for a `log` setup (6 M downloads, last release 2022, repo pushed 2026-06-24).

## 2. Unified log behavior for a user agent

- **Levels on disk.** `man 5 os_log`: "Debug level logging is disabled; Info level is enabled and written to a memory buffer; Default level logging is enabled and persisted to disk." Default, error and fault share the Default level. `man os_log`: info entries are "written out at collection time"; debug only when requested.
- **Retention.** No man page states a retention time or a size limit. Observed: `/private/var/db/diagnostics/Persist` holds 51 files, 507 MB, the oldest written 2026-11-28 19:00 (16 hours before this check); `Special` reaches back to 2026-11-11 (`ls -ltT`). The whole machine shares this store. Days or weeks of maq history are **not reliable**.
- **Reading.** `log show --predicate 'subsystem == "..."' --style ndjson` works as the user; the output ends with a `{"count":N,"finished":1}` record. `--info` and `--debug` are needed to show those levels (`man log`, `show`). `log collect --last 1m --output x.logarchive` worked without root here.
- **Raising persistence.** `log config --subsystem X --mode "persist:info"` exists, but `man log` says config "Requires root access", and the probe returned `Must be root to run 'config' command`. A configuration profile also needs admin rights: system profiles live in `/System/Library/Preferences/Logging/Subsystems`, and app profiles go in an app's `Info.plist` `OSLogPreferences` (`man 5 os_log`). maq is a bare binary with no app bundle, so the second route does not apply (unverified whether an embedded `Info.plist` section in a CLI binary works).

## 3. File-logging crates with size caps

| Crate | Size rotation | Bounded file count | Non-blocking / lossy | Timestamps | Weight | Maintenance |
|---|---|---|---|---|---|---|
| `tracing-appender` 0.2.5 | **no**: `Rotation` is MINUTELY, HOURLY, DAILY, WEEKLY, NEVER only (`src/rolling.rs:501-509`) | `max_log_files` | `non_blocking(writer)` takes any `Write`; lossy by default, 128 000 lines buffer (`src/non_blocking.rs:67, 203`) | from the subscriber | crossbeam-channel, parking_lot, symlink, thiserror, time, tracing-subscriber | tokio-rs, released 2026-04-17 |
| `file-rotate` 0.9.0 | yes: `ContentLimit::Bytes`, `BytesSurpassed`, `Lines`, `Time` | `FileLimit::MaxFiles`, `Age` | none; synchronous `Write` | none (it is a writer) | flate2, jiff | released 2026-11-23, MIT |
| `logroller` 0.1.12 | yes: `Rotation::SizeBased(RotationSize::MB(..))` | `max_keep_files` | none | none | chrono, flate2, regex, thiserror (xz, tracing optional) | released 2026-07-01, MIT |
| `rolling-file` 0.2.0 | yes: `RollingConditionBasic::max_size` | `max_files` | none | none | chrono | last release 2023-01-14 |
| `flexi_logger` 0.32.0 | yes: `Criterion::Size` | `Cleanup::KeepLogFiles` | `async` mode uses an **unbounded** channel (`src/write_mode.rs:98`): not lossy, memory can grow | yes | jiff, log, thiserror + optional many | released 2026-11-18 |
| `log4rs` 1.4.0 | yes: compound policy, `size` trigger + `fixed_window` roller | yes | none | yes | 22 deps listed; default features include YAML config parsing | released 2025-09-05 |
| `fern` 0.7.1 | no; date-based only (`src/builders.rs:1529`) | no | no | via formatter | small | released 2024-12-15 |
| `simplelog` 0.12.2 | no rotation | no | no | yes | small | released 2024-03-04 |

All rotating crates rename files, which is safe because they open the file themselves. `StandardErrorPath` is then needed only for startup errors and panics, and must name **another** file, or fd 2 keeps the old inode after a rename (verified on #18).

## 4. The `tracing` facade route

`tracing` + `tracing-subscriber` (`fmt`, default timer `SystemTime`, wall clock, `src/fmt/format/mod.rs:613-617`) + `tracing_appender::non_blocking(FileRotate)` + optionally `tracing-oslog` would give levels, timestamps, a lossy bounded queue and a size cap. What stays custom:

- the armed rule, the 60-tick snapshot and the ring of the last 30 ticks: these are maq state, not logging;
- the gap semantics from #18: `skipped` must count only overflow, and a delta must name its span. `NonBlocking` drops silently in lossy mode; the daemon cannot see which tick was lost without extra code (`error_counter`, unverified as a per-tick signal);
- the startup config error, written before any subscriber exists: it still needs stderr and `StandardErrorPath`;
- `process::exit` drops queued lines unless the `WorkerGuard` is dropped first.

The cost is roughly 10 to 15 new crates (direct deps listed in the table above, plus their own), more cargo-deny and osv-scanner surface, for about 30 lines of truncation code saved.

## 5. Recommendation

| Option | New deps | Bound | Lossy, never blocks | Startup errors | Custom code |
|---|---|---|---|---|---|
| **#18 option 1** (StandardErrorPath, `ftruncate` past 20 MB, tail to `daemon.log.1`) | 0 | cap + one `.1` file | yes, existing `sync_channel(8)` + `try_send` | yes, same file | policy, ring, timestamp, cap |
| `file-rotate` in the diagnostics thread + StandardErrorPath for startup | 2 (flate2, jiff) | `MaxFiles` × `Bytes` | yes, existing channel | yes, separate file | policy, ring, timestamp |
| `tracing` stack + `file-rotate` | 10+ | as above | yes, `NonBlocking` lossy | yes, separate file | policy, ring, gap accounting |
| os_log via `oslog`/`tracing-oslog` | 2-5 + Xcode CLT | system-managed | yes | no, needs a file anyway | policy, ring |

Keep option 1. It adds no dependency, keeps the existing channel that drops instead of blocking, and catches startup errors in the same file; a crate would replace only the cap. maq, not the system, sets the history: at about 100 bytes a line, an idle Mac (one line a minute) writes about 150 KB a day, so 20 MB holds months, but a full day armed at 1 Hz writes about 9 MB (estimate, not measured). Export is `cp`. An `oslog` mirror of events can come later for Console.app, but it does not meet the history need.

## Sources

- `man log` (sections `collect`, `config`, `show`, `emit`), run locally.
- `man 3 os_log`, `man 5 os_log`, `man launchd.plist` (`StandardErrorPath`), run locally.
- `$(xcrun --show-sdk-path)/usr/include/os/log.h`, lines 202-206, 240, 450-459.
- Probes: `log emit` with and without `--public`, `log show`, `log config --status`, `log collect --last 1m`, `ls -ltT` and `du -sh` on `/private/var/db/diagnostics/{Persist,Special}`.
- crates.io API, `https://crates.io/api/v1/crates/<name>` for versions, release dates, downloads, licenses, repositories: oslog, tracing-oslog, objc2-os-log, apple-sys, apple-log, tracing, tracing-subscriber, tracing-appender, file-rotate, rolling-file, logroller, flexi_logger, log4rs, fern, simplelog, tracing-rolling-file.
- Crate sources from `https://static.crates.io/crates/<name>/<name>-<version>.crate`, at the versions in the tables; the files are cited inline.
- Repo state via `gh api repos/<owner>/<repo>` (e.g. https://github.com/steven-joruk/oslog, https://github.com/Absolucy/tracing-oslog).
- Issue: `gh issue view 18 -R alvistar/maq --comments`.
