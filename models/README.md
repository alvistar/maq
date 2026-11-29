# Models

The governing models of maq, one Quint model per order between writers that crosses a process or a
lock (`CLAUDE.md`, "Models"). Write and run them with the `quint-modelling` skill in
`.claude/skills/quint-modelling/`.

| Model | Governs | Code |
|---|---|---|
| `control.qnt` | Brake and cliff authorization between `maq daemon` and the `maq run` clients: the expiry, the dropped connection, the cliff hold after an expired kill (#7) | `src/queue.rs` (control), `src/client.rs` (`RunningJob::control`), the `expires` field in `src/protocol.rs` |

## Running

```sh
../.claude/skills/quint-modelling/scripts/tlamc.sh install   # once per machine
quint typecheck control.qnt                                  # after every edit
./check.sh                                                   # every row; exit 1 on a changed verdict
```

`check.sh` compiles the model once and runs tla-mc for each row: an invariant, the rules turned off,
the verdict expected and why. A rule turned off must bring its counterexample back. `noLateSignal`
is expected to fail with every rule on: it is the residual window, a client paused between its
expiry check and its signal, which the hold and the kept reservation make harmless.

## Results

On 2026-11-29, quint 0.33.1 and tla-mc v0.3.0 on an Apple Silicon Mac, bounds in `control.qnt`
(3 jobs, 7 ticks, one pause):

| Invariant | Rules off | Verdict | Distinct states |
|---|---|---|---|
| `safe` | none | holds | 38,368,290 |
| `safe` | `EXPIRY` | counterexample (stall) | 120 |
| `safe` | `KILL_HOLD` | counterexample (kill spacing) | 13,416 |
| `safe` | `CLIENT_CHECK` | holds: defence in depth | 24,729,525 |
| `noLateSignal` | none | counterexample (residual window) | 270 |

The checker is tla-mc; TLC is not run (`CLAUDE.md`, "Models"). The models are not in CI: run
`./check.sh` by hand when a model or the code it governs changes, and update this table.
