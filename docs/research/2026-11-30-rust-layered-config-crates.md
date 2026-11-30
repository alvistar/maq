# Layered configuration in Rust (flag > env > file > default) for maq

Checked 2026-11-30 on macOS 26.6.2 (25G83), rustc 1.100.0. Context: the proposed `log_file` key in `config.toml` plus a `--log` option on `maq service install`, the option winning. maq today has a hand parser (`src/cli.rs`, 128 lines) and loads `config.toml` with `serde` + `toml` 1 and `#[serde(deny_unknown_fields)]` (`src/config.rs`). No code was changed.

Method: crates.io API (`https://crates.io/api/v1/crates/<name>` and `/<version>/dependencies`), crate sources downloaded from `static.crates.io` and read, GitHub repo metadata via `gh api repos/<owner>/<repo>`, and a probe binary built in the session scratchpad that runs figment 0.10.19, config 0.15.27 and clap 4.6.10 against maq-shaped structs. A claim marked "probe" was observed in that run.

## Summary and recommendation

- **The established idiom** for flag > env > file > default is: clap parses the flags into a `Serialize` struct, and a layering crate merges it last over env and file (figment: `Toml::file` → `Env::prefixed` → `Serialized::defaults(&cli)`; config-rs: `File` → `Environment` → `set_override`). clap's own `env = "..."` attribute covers flag > env > default only; clap has no config-file layer (the open request is clap-rs/clap#748, opened 2016).
- **`deny_unknown_fields` and a `MAQ_` prefix collide.** With `Env::prefixed("MAQ_")` (figment) or `Environment::with_prefix("MAQ")` (config-rs), `MAQ_SOCKET` becomes the key `socket` and extraction fails with "unknown field" (probe). `MAQ_JOB` is set in every job's environment (`src/client.rs:642`), so this would fire in practice. figment fixes it with `.only(&[...])` or `.filter(...)`; config-rs has no key filter and needs `.source(Some(map))` with a map you filter yourself.
- **Unit strings survive env**, with one figment trap: figment parses env values as TOML-like values, so `MAQ_DEFAULT_REQUEST=20` arrives as an integer and a `String::deserialize`-based deserializer rejects it ("invalid type: found unsigned int `20`, expected a string"). `20M` and `30s` stay strings and work (probe). config-rs and confique hand strings through.
- **Error provenance**: plain `toml` already gives the best file errors (line, column, caret). figment names the source (`in bad.toml TOML file`, `in `MAQ_` environment variable(s)`) but no line. config-rs names only the key (probe).
- **Recommendation for maq: no new crate for this change.** One key with two layers (flag > file > default) is a one-line merge: `cli_log.or(config.log_file).unwrap_or_else(|| service::log_path(&home))`. An env layer for config keys would buy nothing under launchd, because the LaunchAgent does not get the user's shell environment (section 6), and `MAQ_*` are process-control variables, not config keys. If the CLI grows enough to want a parser crate, `lexopt` (0 dependencies, MIT, about 1 KB of binary here) fits the hand style; `clap` derive is the mainstream choice at about +390 KB stripped and 13 to 20 crates. If a layering crate is ever needed, prefer `config` 0.15 (it shares maq's `toml` 1 stack) over the released `figment` 0.10.19 (it pulls a second `toml` 0.8 stack, last release 2024-05-17).
- **Design caveat, not a crate question:** `StandardErrorPath` is written into the plist at `service install` time (`src/service.rs:16-37`). If `log_file` in `config.toml` feeds that path, a later edit of `config.toml` changes nothing until the user reinstalls the service. The daemon must also accept `log_file` as a key, or `deny_unknown_fields` rejects the file at daemon start.

## 1. Crates at a glance

Data from the crates.io API on 2026-11-30 (`https://crates.io/api/v1/crates/<name>`; "recent" is crates.io's 90-day count). "Direct deps" counts `kind = normal` entries of the latest stable version's `/dependencies`, with the optional ones in brackets. Repo activity from `gh api repos/<owner>/<repo>` (`pushed_at`, stars, open issues + PRs).

### 1a. Argument parsers

| Crate | Latest | Released | License | Total / recent downloads | Direct deps | Repo activity |
|---|---|---|---|---|---|---|
| `clap` | 4.6.10 | 2026-11-24 | MIT OR Apache-2.0 | 1 400.7 M / 306.5 M | 2 (1 opt): `clap_builder`, `clap_derive` opt | clap-rs/clap, pushed 2026-11-26, 16 949 stars, 456 open |
| `argh` | 0.1.19 | 2026-03-16 | **BSD-3-Clause** | 19.0 M / 3.3 M | 3 (1 opt) | google/argh, pushed 2026-05-27, 1 962 stars, 80 open |
| `bpaf` | 0.9.29 | 2026-11-12 | MIT OR Apache-2.0 | 10.4 M / 2.8 M | 3 (all opt) | pacak/bpaf, pushed 2026-11-12, 472 stars, 68 open |
| `lexopt` | 0.3.2 | 2026-02-28 | MIT | 16.1 M / 3.8 M | 0 | blyxxyz/lexopt, pushed 2026-02-28, 425 stars, 3 open |
| `pico-args` | 0.5.0 | 2022-06-04 | MIT | 102.2 M / 31.3 M | 0 | RazrFalcon/pico-args, pushed 2023-10-19, 645 stars, 3 open |

`clap_builder` 4.6.10 itself needs `anstyle` and `clap_lex`, with `anstream`, `strsim`, `terminal_size`, `unicase`, `unicode-width`, `backtrace` optional (`https://crates.io/api/v1/crates/clap_builder/4.6.10/dependencies`). pico-args is widely used but unreleased since 2022 and its repo has been quiet since 2023: stable, not active.

### 1b. Config-layering crates

| Crate | Latest | Released | License | Total / recent downloads | Direct deps | Repo activity |
|---|---|---|---|---|---|---|
| `config` (config-rs) | 0.15.27 | 2026-09-30 | MIT OR Apache-2.0 | 134.6 M / 24.4 M | 14 (11 opt); required: `pathdiff`, `serde_core`, `winnow` | rust-cli/config-rs, pushed 2026-11-20, 3 230 stars, 139 open |
| `figment` | 0.10.19 | **2024-05-17** | MIT OR Apache-2.0 | 50.6 M / 14.3 M | 9 (6 opt); required: `atomic`, `serde`, `uncased` | SergioBenitez/Figment, pushed 2026-11-21, 921 stars, 3 open |
| `confique` | 0.5.0 | 2026-11-22 | MIT OR Apache-2.0 | 0.67 M / 0.22 M | 5 (3 opt) | LukasKalbertodt/confique, pushed 2026-11-22, 224 stars, 19 open |
| `twelf` | 0.15.0 | 2024-03-11 | MIT | 0.40 M / 0.06 M | 13 (8 opt); env via `envy` 0.4, TOML via `toml` **0.5** | bnjjj/twelf, pushed 2024-05-27, 122 stars, 16 open |
| `ortho_config` | 0.11.0 | 2026-11-15 | **ISC** | 0.07 M / 0.04 M | 21 (6 opt), built on `figment` + `clap` | leynos/ortho-config, pushed 2026-11-30, 1 star, 85 open |
| `clap-serde-derive` | 1.0.0 | 2026-11-09 | **AGPL-3.0-or-later** | 0.48 M / 0.08 M | 3: `clap`, `clap-serde-proc`, `serde` | gitlab.com/DPDmancul/clap-serde-derive (not checked) |
| `clap_serde` | 0.5.1 | 2022-10-01 | MIT OR Apache-2.0 | 0.20 M / 0.03 M | 4 (2 opt) | aobatact/clap-serde, pushed 2026-11-29, 23 stars |
| `clap-config-file` | 0.6.0 | 2025-09-23 | MIT | 0.11 M / 0.05 M | 7, includes `config` and `syn` | bodo-run/clap-config-file (not checked) |

Env-only helpers seen on the way: `envy` 0.4.2 (25.4 M downloads, last release 2021-01-04) and `serde-env` 0.3.0 (3.6 M, 2026-04-15).

Maintenance notes:
- figment's `master` is active (commits on 2026-11-20 and 2026-11-21: "Add 'Dict::coalesce()'", "Use 'serde-saphyr' for YAML") and its `Cargo.toml` there moves TOML to `toml_edit` 0.25 (`gh api repos/SergioBenitez/Figment/contents/Cargo.toml`). None of it is released: crates.io still serves 0.10.19 from 2024-05-17.
- twelf has had no release or push since 2024 and depends on `toml` 0.5 and `serde_yaml` 0.8 (its `Cargo.toml` in the 0.15.0 crate).
- maq's `deny.toml` allows only MIT, Apache-2.0, Apache-2.0 WITH LLVM-exception and Unicode-3.0. `argh` (BSD-3-Clause), `ortho_config` (ISC) and `clap-serde-derive` (AGPL-3.0) would fail `cargo deny check licenses` without a policy change.

## 2. The idiom: clap args + TOML + env

### 2a. clap's `env` attribute (flag > env > default only)

With the `env` feature, `#[arg(long, env = "MAQ_X")]` reads the variable "when argument is not present. If it is not present in the environment, then default rules will apply" (`Arg::env`, https://docs.rs/clap/4.6.10/clap/struct.Arg.html#method.env; source `clap_builder-4.6.10/src/builder/arg.rs:2040-2213`). So clap alone gives flag > env > `default_value`. It cannot see a config file: to add one, either fill `default_value` from the file before parsing (two-pass), or merge after parsing. The request for clap to accept "external argv" from another source is still open (https://github.com/clap-rs/clap/issues/748, opened 2016-11-13). The trailing `-- cmd…` of `maq run` maps to `#[arg(last = true)]` or `trailing_var_arg = true` (`Arg::trailing_var_arg` and `Arg::last` docs, same page; `last` "failing to use the `--` syntax results in an error").

### 2b. figment: `Serialized` provider last

figment's model is ordered providers where `merge` lets the later provider win (https://docs.rs/figment/0.10.19/figment/struct.Figment.html#method.merge). The clap struct becomes a provider through `Serialized::defaults` (https://docs.rs/figment/0.10.19/figment/providers/struct.Serialized.html). Probe-verified sketch for the maq case:

```rust
#[derive(clap::Parser, serde::Serialize)]
struct InstallArgs {
    #[arg(long = "log")]
    #[serde(rename = "log_file", skip_serializing_if = "Option::is_none")]
    log: Option<PathBuf>,
}

let config: Config = Figment::new()                        // defaults: #[serde(default)] on Config
    .merge(Toml::file(&config_path))                       // file
    .merge(Env::prefixed("MAQ_").only(&["log_file"]))      // env, restricted (section 3)
    .merge(Serialized::defaults(&args))                    // flags win
    .extract()?;
```

Trap (probe): without `skip_serializing_if = "Option::is_none"`, an absent `--log` serializes as an empty value and **erases** the file's `log_file`, giving `None`. Every optional flag needs that attribute.

### 2c. config-rs: overrides last

`Config::builder().add_source(File::with_name(..).required(false)).add_source(Environment::with_prefix("MAQ")).set_override_option("log_file", cli.log)?.build()?.try_deserialize()` (builder API: https://docs.rs/config/0.15.27/config/builder/struct.ConfigBuilder.html). Later sources and overrides win.

### 2d. Hand merge (what maq needs today)

```rust
let config = Config::load(&config_path, None)?;            // file > default, as today
let log = args.log.or(config.log_file).unwrap_or_else(|| service::log_path(&home));
```

One key, two layers, no new dependency, and the existing `toml` error messages stay (section 5).

## 3. `deny_unknown_fields` with an env prefix

maq reads `MAQ_SOCKET` (`src/cli.rs:109`), `MAQ_JOB` (`src/main.rs:27`, set for every job in `src/client.rs:642`) and `MAQ_SERVICE_DRY_RUN` (`src/main.rs:35`). None is a config key.

| Crate | What a prefix collects | Result with `deny_unknown_fields` | How to restrict |
|---|---|---|---|
| figment 0.10.19 | `Env::prefixed("MAQ_")` keeps every variable starting with the prefix, strips it, lowercases the rest (`src/providers/env.rs:198-208`, https://docs.rs/figment/0.10.19/src/figment/providers/env.rs.html) | **fails**: `unknown field: found `socket`, expected ``default_request` or `log_file`` for key "SOCKET" in `MAQ_` environment variable(s)` (probe) | `.only(&["log_file", ...])` keeps listed keys only (`env.rs:463`); `.ignore(&[...])` (`env.rs:434`); `.filter(\|k\| ...)` (`env.rs:232`). With `.only`, `MAQ_SOCKET`, `MAQ_JOB`, `MAQ_SERVICE_DRY_RUN` set gave `Ok` (probe) |
| config 0.15.27 | `Environment::with_prefix("MAQ")` matches `maq_` case-insensitively and strips it (`src/env.rs:238-282`, https://docs.rs/config/0.15.27/src/config/env.rs.html) | **fails**: `unknown field `socket`, expected `default_request` or `log_file`` (probe) | No key filter in the API (`env.rs` public fns: prefix, separator, list options, `try_parsing`, `keep_prefix`, `ignore_empty`). Use `.source(Some(map))` (`env.rs:227`) with a map you built from `std::env::vars()` and filtered |
| confique 0.5.0 | No prefix scan: each field names its variable, `#[config(env = "PORT")]` (README; `src/internal.rs:72-104` reads one `std::env::var(key)` per field) | Not applicable: only declared variables are read | Already restricted. Note its generated layer struct carries no `deny_unknown_fields` (`confique-macro-0.0.15/src/gen/mod.rs:113`), so unknown **file** keys are likely ignored (from source, not run) |
| twelf 0.15.0 | `Layer::Env(Some(prefix))` calls `envy::prefixed(prefix).from_env()` into a generated all-optional struct (`config-derive-0.15.0/src/lib.rs:273-281`) | Not verified whether the generated struct copies `deny_unknown_fields`; envy ignores unknown keys unless the target struct denies them | No filter API seen |
| ortho_config 0.11.0 | Built on figment (direct dependency) | Not run | Not checked |

## 4. Unit strings ("30s", "20M") from env

maq's deserializers all start with `String::deserialize` (`src/config.rs`: `parse_budget`, `parse_memory`, `parse_duration`).

- **figment.** Env values are parsed "as a [`Value`], with syntax resembling TOML": `true`/`false` become bools, unsigned integers `Num::USize`, anything with `.` a float, `[..]` arrays, `{..}` dicts, everything else a string (`src/providers/env.rs:15-31`, parsed at `env.rs:617`). figment's deserializer forwards `deserialize_string` to `deserialize_any` (`src/value/de.rs:176-180`), so the visitor sees the parsed type. Probe: `MAQ_DEFAULT_REQUEST=30M` gives 31 457 280; `=20X` gives maq's own message; `=20` gives `invalid type: found unsigned int `20`, expected a string`. The same input in `config.toml` (`default_request = 20`) fails the same way today, so the behaviour is consistent, but a value like `MAQ_BUDGET=75` would fail where a user might expect a string. A float field such as `gate_close_ratio` accepts `MAQ_GATE_CLOSE_RATIO=1` because serde's `f64` visitor takes integers (serde behaviour, not probed).
- **config-rs.** Without `try_parsing` every env value is `ValueKind::String` (`src/env.rs:306-336`). With `try_parsing(true)` it tries bool, i64, f64 first, but `deserialize_string` calls `into_string()`, which converts scalars back to text (`src/de.rs:123-129`). Probe: `MAQ_DEFAULT_REQUEST=20` with `try_parsing(true)` reached maq's deserializer as `"20"` and produced maq's message.
- **confique.** The env deserializer wraps the raw string (`src/env/mod.rs:77-81`, `into_deserializer`), so `String::deserialize` works; `parse_env = fn` gives a custom parser per field.

## 5. Where errors say the bad value came from

Probe output, same bad value `default_request = "20X"` or an unknown key:

| Source of error | Message |
|---|---|
| `toml` 1 directly (maq today) | `TOML parse error at line 1, column 19` + the line + a caret under `"20X"` + `expected an integer followed by G or M`. Unknown key: line 2, column 1, caret under `bogus` |
| figment, TOML file | `expected an integer followed by G or M for key "default.default_request" in bad.toml TOML file`: file name, key with figment's profile prefix, **no line** |
| figment, env | `... for key "DEFAULT_REQUEST" in `MAQ_` environment variable(s)`: names the variable minus the prefix |
| config-rs, file or env | `expected an integer followed by G or M for key `default_request``: **no source** in either case (the `origin` field exists, `src/error.rs:68-90`, but was empty here) |
| confique, env | `EnvDeserialization { key, field, msg }` carries the variable name (`src/error.rs:61-65`); file errors carry the path for I/O (`error.rs:118-121`); line numbers not checked |

figment's `Error` also exposes `metadata.source` and `path` for custom rendering (`src/error.rs:89-97`, Display at `error.rs:479-500`). Line numbers are lost in every layering crate checked, because each converts the file into its own value tree before serde runs.

## 6. Cost: build time, binary size, dependencies

Seven minimal binaries, each parsing a `run [--mem N] -- cmd…` shape, `cargo build --release`, `strip = true`, separate target directories. sccache is the configured `rustc-wrapper` on this Mac, so the times are warm-cache and only indicative.

| Parser | Stripped binary | Build (warm) | Crates in tree (normal + proc-macro) |
|---|---|---|---|
| hand-written | 359 888 B | 0.3 s | 1 |
| `pico-args` 0.5 | 359 824 B | 0.4 s | 2 |
| `lexopt` 0.3 | 360 896 B | 0.5 s | 2 |
| `argh` 0.1 | 376 720 B | 4.1 s | 14 |
| `bpaf` 0.9 derive | 528 976 B | 1.6 s | 9 |
| `clap` 4.6 derive, no default features + help/usage/error-context | 713 904 B | 2.7 s | 13 |
| `clap` 4.6 derive + env, default features | 747 696 B | 2.2 s | 20 |

clap derive with defaults brings `anstream`, `anstyle`(-parse, -query), `clap_builder`, `clap_derive`, `clap_lex`, `colorchoice`, `heck`, `is_terminal_polyfill`, `strsim`, `utf8parse` and `syn` 3 / `quote` / `proc-macro2` (`cargo tree -e normal`). All are MIT OR Apache-2.0 (plus Unicode-3.0 for `unicode-ident`), so maq's license policy passes (not run through `cargo deny`).

Layering crates (from `cargo tree -p` in the probe):
- `figment` 0.10.19 with `toml,env` pulls `toml` **0.8.23**, `toml_edit` 0.22, `winnow` 0.7, `serde_spanned` 0.6, `pear` + `pear_codegen` (proc-macro), `proc-macro2-diagnostics`, `syn` **2**, `yansi`, `uncased`, `inlinable_string`. maq already uses `toml` 1, so this duplicates the TOML stack and adds a second `syn`; maq's `deny.toml` sets `multiple-versions = "warn"`, so it would warn, not fail.
- `config` 0.15.27 with only `toml` pulls `toml` 1.2.3, `toml_parser`, `toml_writer`, `toml_datetime` 1, `serde_spanned` 1, `winnow` 1, `pathdiff`: the same `toml` major maq has.

For osv-scanner and `cargo deny check advisories`, each added crate is more surface to watch; no advisory against these versions was looked up (unverified).

## 7. launchd does not pass the shell environment

`man launchd.plist` (macOS 26.6.2, `man launchd.plist | col -b`):

> EnvironmentVariables <dictionary of strings>
> This optional key is used to specify additional environmental variables to be set before running the job. [...] Values other than strings will be ignored.

The man page does not state in one sentence that agents miss the login shell's variables; it follows from launchd, not a shell, being the parent, and from `EnvironmentVariables` and `launchctl setenv` ("Specify an environment variable to be set on all future processes launched by launchd in the caller's context", `man launchctl`) being the documented ways in. Observed here: `launchctl print gui/$(id -u)` shows a domain `environment` of 20 entries, all set by `launchctl setenv`, against 148 variables in the interactive shell; it has no `PATH`, `HOME` or `MAQ_*` entry. maq's plist already relies on this: it hard-codes absolute paths because "launchd expands neither `~` nor `$HOME`" (`src/service.rs:11-13`).

Consequence for maq: a `MAQ_LOG_FILE` set in `~/.zshrc` never reaches `maq daemon` under the LaunchAgent. It could only reach `maq service install`, which runs in the shell. So an env layer for `log_file` adds a third way to set a value at install time and no way at run time, unless `service install` also copies it into `EnvironmentVariables`.

## Addendum: clap + confique probe (2026-11-30)

A scratchpad probe built confique 0.5.0 (feature `toml`) with clap 4 derive on a reduced `Conf` (`profile`, `freeze_ratio`, `budget` with a `"24G"` deserializer, `log_file`). It corrects two points above that were read from source, not run.

- **Unknown file keys.** Without an attribute, a typo (`freeze_ration = 0.55`) is ignored silently and the profile value is used. With `#[config(layer_attr(serde(deny_unknown_fields)))]` on the struct, the file is rejected: `unknown field `freeze_ration`, expected one of …`. The attribute is documented (`confique-0.5.0/src/_derive/layer_attr.md`).
- **Line and column survive.** confique hands the file to `toml`, so a bad value reports `TOML parse error at line 3, column 10` with the caret, and the file name. Trap: `Display` prints that detail only in alternate form (`{e:#}`, `src/error.rs:127-133`); plain `{e}` prints only "failed to deserialize configuration from file '…'".
- **Profiles fit in two passes.** Load the file layer alone (`confique::File::new(path)?.load::<ConfLayer>()`), read `profile` from the CLI, the env or that layer, then `Conf::builder().layer(cli).layer(env).layer(file).layer(profile_layer).load()`: earlier layers win (`src/builder.rs:13-15`), and the generated `ConfLayer` fields can be built by hand. Probe: a file key wins over the profile, `--profile cautious` wins over the file's `profile = "packed"`, `--log` fills `log_file`.
- **Env.** `MAQ_JOB` and `MAQ_SOCKET` are ignored (only declared variables are read); `MAQ_BUDGET=20M` works; `MAQ_BUDGET=20` reaches the deserializer as text and gets maq's own message, naming the variable.
- **Missing file** gives an empty layer, as maq does today.
- **Footprint.** Beyond what maq already has (`serde`, `toml` 1, `syn`), confique adds `confique` and `confique-macro`.
