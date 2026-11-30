# How to send agents and builds through maq

Put `maq run --mem <n>G --` in front of every long command, from every agent and terminal, so they
share one queue instead of running all at once.

## Prerequisites

- maq installed and its service running (`maq status` prints the header).
- The command's memory peak, roughly. Activity Monitor's Memory column, or the `FOOTPRINT` column of
  `maq status` during a run, gives it.

## Steps

1. Measure or estimate the peak of the command, then wrap it:

   ```sh
   maq run --mem 6G -- cargo test
   ```

   `--mem` takes an integer with `G` (GiB) or `M` (MiB): `6G`, `512M`. A bare number exits 125.

2. Declare one request per command, the sum of what it runs in parallel. A script that starts three
   workers of 4 GiB each declares 12 GiB:

   ```sh
   maq run --mem 12G -- ./rules.sh -j 3
   ```

3. Let nested calls through. `maq run` sets `MAQ_JOB` in the command's environment. A `maq run`
   inside a queue job sees `MAQ_JOB` and runs its command directly, without the daemon, so the
   outer request must cover the inner commands too.

4. Leave CI alone. With `CI=true`, `maq run` runs the command directly. The same scripts work in CI
   with no daemon.

5. Tell your agents to use it. Put the rule where the agent reads its instructions, for example in
   `CLAUDE.md` or `AGENTS.md`:

   ```markdown
   Run tests, builds and model checks through `maq run --mem <peak> -- <command>`.
   ```

## Verification

Run two wrapped commands whose requests do not fit together in the budget. The second one prints
`maq: waiting for memory: need …, … free in budget`, and `maq status` lists one `running` and one
`waiting` job.

After a run, `maq run` warns when the job used more than it declared:

```
maq: peak 9G > request 6G
```

Raise `--mem` for that command.

## Troubleshooting

| What you see | Cause and fix |
|---|---|
| `maq: no --mem specified, requesting 4G` | No `--mem`: the job asks for `default_request` (4 GiB). Add `--mem`. |
| `maq: error: invalid value '6' for '--mem <SIZE>': expected an integer followed by G or M` (exit 125) | `--mem 6` or `--mem 6GB`. Write `6G`. |
| `maq: daemon did not respond, run maq service install` (exit 125) | The daemon is not running. `maq run` tried for 30 s and did not run the command. Run `maq service install`. |
| `maq: waiting for the pressure gate` | macOS is under memory pressure, from the queue or from other apps. The job starts when pressure drops. |
| `maq: waiting behind the head` | The oldest waiting job has waited more than 10 min, so nothing else starts until it fits. |
| `maq: frozen` while the command runs | The brake stopped the newest job under pressure. It prints `maq: resumed` when pressure drops. Ctrl-C still works. |
| exit 137 and `maq: killed at the cliff 2 times, not retrying` | The Mac reached the cliff twice with this job. Lower its parallelism or its peak. |

The [CLI reference](../reference/cli.md) lists every `maq:` line and exit code.
