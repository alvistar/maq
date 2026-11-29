# How to choose a profile

Pick how close to memory trouble maq lets your Mac go: the profile sets the memory budget and the
thresholds of the pressure gate and the brake together.

## Prerequisites

- maq installed and its service running.
- Activity Monitor open on the Memory tab, to see the pressure graph while you work.

## The three profiles

| Profile | Budget | Admission stops | Brake freezes | Pick it when |
|---|---|---|---|---|
| `cautious` | 50 % of RAM | nc/c below 1.0 for 1 s | nc/c below 1.0 on average over 5 s | you use the Mac interactively while the queue runs and want it to stay green |
| `balanced` (default) | 75 % of RAM | nc/c below 1.0 on average over 5 s | nc/c below 0.67 on average over 2 s | most work: the Mac may turn yellow, maq freezes when pressure-driven swap starts |
| `packed` | 90 % of RAM | nc/c below 0.8 on average over 3 s | nc/c below 0.6 for 1 s | an unattended batch where throughput matters more than a responsive desktop |

nc/c is the ratio macOS uses for its own pressure colours: uncompressed available memory over
memory held by the compressor. The graph in Activity Monitor turns yellow below 1.0 and red below
about 0.52. [How maq protects memory](../explanation/how-maq-protects-memory.md) explains the
numbers.

## Steps

1. Choose a profile from the table.

2. Write it in `~/Library/Application Support/maq/config.toml`:

   ```toml
   profile = "packed"
   ```

3. Restart the daemon so it reads the file:

   ```sh
   maq service install
   ```

4. Optional: change one threshold and keep the rest of the profile. A key written in the config wins
   over its profile's value:

   ```toml
   profile = "balanced"
   budget = "32G"
   ```

To try a profile without editing the config, stop the service and run the daemon in a terminal:

```sh
maq service uninstall
maq daemon --profile packed
```

`--profile` wins over the config's `profile` key. Press Ctrl-C to stop it, then run
`maq service install` to go back to the service.

## Verification

Run your usual load and watch Activity Monitor's pressure graph:

- Jobs that wait with `maq: waiting for the pressure gate` while the graph is green mean the profile
  is too cautious for this load.
- `maq: frozen` lines followed by `maq: resumed` mean the brake is working.
- A red graph means pressure came faster than the brake, or from outside the queue: choose a more
  cautious profile.

## Troubleshooting

| What you see | Cause and fix |
|---|---|
| `maq status` fails with an error such as `maq: No such file or directory (os error 2)` after `maq service install` | The daemon refused its config, and launchd keeps restarting it. Run `maq service uninstall`, then `maq daemon` in a terminal: it prints the error, for example `unknown profile "turbo": expected cautious, balanced or packed` or `duplicate key`. Fix the file, then `maq service install`. |
| The Mac swaps while the graph is green | Normal: macOS compresses and swaps cold pages before pressure rises. The brake acts on pressure, not on swap. |
| Jobs stay waiting with plenty of free RAM | The budget is full of reservations: a reservation is the request or the footprint, whichever is larger. Lower `--mem` on jobs that declare too much, or raise `budget`. |

All keys are in the [configuration reference](../reference/config.md).
