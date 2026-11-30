# Configuration reference

The daemon reads `~/Library/Application Support/maq/config.toml` once, when it starts. Run
`maq service install` after each change to restart it. The file is optional, and so is every key in
it: a key left out takes its profile's value or the default below.

The daemon refuses to start, and exits 125 with the file's path and the reason, when the file
(a key or value error also names its line and column):

- is not valid TOML (a key written twice, for example), or is larger than 64 KiB;
- has an unknown key;
- has a value of the wrong form or out of range (see "Checks").

## Value forms

| Form | Syntax | Examples |
|---|---|---|
| memory | a string: an integer, then `G` (GiB) or `M` (MiB) | `"24G"`, `"512M"` |
| percentage | a string: an integer from 1 to 100, then `%` (`budget` only) | `"75%"` |
| duration | a string: an integer, then `s`, `m` or `h` | `"10s"`, `"5m"`, `"1h"` |
| ratio | a TOML number | `1.0`, `0.67` |

## Profile

| Key | Default | Meaning |
|---|---|---|
| `profile` | `"balanced"` | `"cautious"`, `"balanced"` or `"packed"`: fills `budget`, `gate_close_ratio`, `gate_close_window`, `freeze_ratio` and `freeze_avg_window`. `maq daemon --profile <name>` wins over this key. |

| Profile | `budget` | `gate_close_ratio` | `gate_close_window` | `freeze_ratio` | `freeze_avg_window` |
|---|---|---|---|---|---|
| `cautious` | `"50%"` | 1.0 | `"1s"` | 1.0 | `"5s"` |
| `balanced` | `"75%"` | 1.0 | `"5s"` | 0.67 | `"2s"` |
| `packed` | `"90%"` | 0.8 | `"3s"` | 0.6 | `"1s"` |

A key written in the file wins over its profile's value. [How to choose a profile](../how-to/choose-a-profile.md)
says which to pick.

## Admission

| Key | Default | Meaning |
|---|---|---|
| `budget` | from the profile | The memory budget: what all running and frozen jobs together may reserve. A percentage of physical RAM, or an absolute memory value (`"32G"`). |
| `default_request` | `"4G"` | The memory request of a `maq run` without `--mem`. |
| `head_pass_limit` | `"10m"` | A later job may start before the oldest waiting job (the head) only while the head has waited less than this. |
| `gate_close_ratio` | from the profile | The pressure gate closes when nc/c, averaged over `gate_close_window`, is below this. |
| `gate_close_window` | from the profile | The window of that average. |
| `gate_open_ratio` | `1.25` | The gate opens again when nc/c stays above this for `gate_open_calm`. A frozen job resumes on the same condition. |
| `gate_open_calm` | `"10s"` | How long nc/c must stay above `gate_open_ratio`. Also the first calm time of a frozen job. |
| `restart_wait` | `"5s"` | After a start, how long the daemon waits for running jobs to reconnect before it grants anything. |
| `tick` | `"1s"` | How often the daemon measures pressure and footprints. |

The gate is always closed at macOS pressure level 4 (critical), whatever the ratios.

## Brake

| Key | Default | Meaning |
|---|---|---|
| `freeze_ratio` | from the profile | The brake freezes the newest running job when nc/c, averaged over `freeze_avg_window`, is below this. |
| `freeze_avg_window` | from the profile | The window of that average. |
| `freeze_interval` | `"20s"` | The shortest time between two freezes. |
| `resume_interval` | `"20s"` | The shortest time between two resumes. |
| `damping_window` | `"5m"` | A job frozen again within this time of its resume doubles its calm time. |
| `damping_max_calm` | `"160s"` | The longest calm time damping can reach. |

## Cliff

| Key | Default | Meaning |
|---|---|---|
| `cliff_compressor_ratio` | `0.90` | The cliff is near when the compressor's segments or pages reach this share of their limit. |
| `cliff_swap_disk_min` | `"8G"` | The cliff is near when free swap plus free disk on `/System/Volumes/VM` is below this. |
| `cliff_stuck_swap_min` | `"256M"` | The cliff is near when free swap stays below this … |
| `cliff_stuck_swap_for` | `"15s"` | … for longer than this, with total swap not growing. |
| `cliff_kill_interval` | `"10s"` | The shortest time between two cliff kills. |
| `max_attempts` | `2` | How many times one command can be killed at the cliff; the last kill makes `maq run` exit 137. |

## Process priority

| Key | Default | Meaning |
|---|---|---|
| `nice` | `0` | When above 0, `maq run` sets the command's nice value to this (`setpriority`) before it starts, so it yields the CPU to other work. |

## Log

| Key | Default | Meaning |
|---|---|---|
| `log_file` | `"~/Library/Logs/maq/daemon.log"` | The daemon's log: an absolute path or one starting with `~/`. `maq service install` writes it into the plist, so run it again after a change; `maq service install --log <path>` wins over it. |
| `log_max_size` | `"20M"` | Past this size the daemon moves the log's tail to `<log_file>.1` and starts the log again. |
| `log_ring` | `"30s"` | How much history before the Mac came under strain the log writes when it does. |
| `log_snapshot_interval` | `"60s"` | How often a calm Mac still gets a pressure and cliff snapshot. |
| `log_arm_compressor_ratio` | `0.5` | A compressor counter over this share of its limit makes the log write every tick. |

## Checks

- `tick`, `gate_close_window` and `freeze_avg_window` must be positive.
- `gate_close_ratio` must be finite and positive.
- `gate_open_ratio` must be finite and greater than `gate_close_ratio`.
- `freeze_ratio` must be finite, positive and below `gate_open_ratio`, so a frozen job never resumes
  into a new freeze.
- `cliff_compressor_ratio` must be in (0, 1].
- `max_attempts` must be positive.
- `nice` must be from 0 to 19.
- `log_file` must be absolute or start with `~/`; `log_max_size` at least `"1M"`; `log_ring` from
  one `tick` to `"10m"`; `log_snapshot_interval` at least one `tick`; `log_arm_compressor_ratio`
  in (0, 1].
- A duration must fit in 32-bit seconds; `budget` must be positive.

## Example

```toml
profile = "packed"
budget = "40G"          # wins over packed's 90 %
default_request = "6G"
nice = 5
```

[`SPEC.md`](../../SPEC.md) §9–§12 gives the rules these keys tune.
