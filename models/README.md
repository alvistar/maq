# Models

The governing models of maq, one Quint model per order between writers that crosses a process or a
lock (`CLAUDE.md`, "Models"). Write and run them with the `formal-verification:quint-modelling` skill
(plugin `formal-verification` of alvistar-skills).

| Model | Governs | Code |
|---|---|---|
| `control.qnt` | Brake and cliff authorization between `maq daemon` and the `maq run` clients: the expiry, the dropped connection, the cliff hold after an expired kill (#7) | `src/queue.rs` (control), `src/client.rs` (`RunningJob::control`), the `expires` field in `src/protocol.rs` |

## Running

```sh
claude plugin install formal-verification@alvistar-skills    # once; then the skill's tlamc.sh install
quint typecheck control.qnt                                  # after every edit
./check.sh                                                   # every row; exit 1 on a changed verdict
```

`check.sh` compiles the model once and runs tla-mc for each row: an invariant, the rules turned off,
the verdict expected and why. A rule turned off must bring its counterexample back. `noLateSignal`
is expected to fail with every rule on: it is the residual window, a client paused between its
expiry check and its signal, which the hold and the kept reservation make harmless.

## Results

On 2026-11-29, quint 0.33.1 and tla-mc v0.3.0 on an Apple Silicon Mac, bounds in `control.qnt`
(3 jobs, one pause, time as ages capped at the longest interval, so every run length is covered);
`./check.sh` took 8 s:

| Invariant | Rules off | Verdict | Distinct states |
|---|---|---|---|
| `safe` | none | holds | 1,289,565 |
| `safe` | `EXPIRY` | counterexample (stall) | about 50 |
| `safe` | `KILL_HOLD` | counterexample (kill spacing) | about 8,000 |
| `safe` | `CLIENT_CHECK` | holds: defence in depth | 1,418,430 |
| `noLateSignal` | none | counterexample (residual window) | about 200 |

A "holds" row explores every state, so its count is exact and repeats. A counterexample row stops at
the first violation the parallel search meets, so its count changes from run to run.

The first version kept an absolute clock bounded at 7 ticks: 38,368,290 distinct states for the
first row. Replacing every timestamp with a capped age cut that by 30 and removed the bound.

The checker is tla-mc. TLC runs once by hand before a release, on the same rows, to look for a
divergence (`quint verify --backend=tlc`): same verdicts, same distinct states.

Before 0.1.0, on 2026-11-29, TLC through `quint verify --backend=tlc` (quint 0.33.1, Temurin 21) gave
the same five verdicts, and the two "holds" rows the same counts: 1,289,565 and 1,418,430 distinct
states. Each row ran with its rules set to `false` in a copy of `control.qnt`. The models are not in
CI: run `./check.sh` by hand when a model or the code it governs changes, and update this table.
