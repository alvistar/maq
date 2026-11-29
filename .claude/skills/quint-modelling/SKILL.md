---
name: quint-modelling
description: Model and verify Quint specifications. Use it to build a pinned scenario for TLC, tell apart the counterexamples of disabled rules, share guards between actions and the stall property, make a Rust-simulator trace reproducible, or make a check run faster (fewer distinct states or less startup). Use it whenever you write, change or run a model under models/, decide whether a rule is redundant, or record a counterexample, even if the task does not say "Quint".
---

# Modelling with Quint

Lessons measured on the Quint model of N-AndGroup/nand-update-agent (`models/` there, commit 37d11ee). Issue
numbers (#n), scenario names and file names in the examples refer to that repository.

## Layout and tools

- **One state, pure components.** One `var sys: State` in the module that composes the actions (see "Use the
  guards for the stall property too"). Name every initial action `init*`. Make each rule a switch, a
  `pure val NAME = true` read by its guard, so a check can turn it off. `scripts/tlamc.sh` relies on all three.
- **Typecheck after every edit:** `quint typecheck main.qnt`.
- **Fast exhaustive check with tla-mc**, the explicit-state checker written in Rust: `scripts/tlamc.sh install`
  once per machine (needs cargo), then `scripts/tlamc.sh compile` once per model change and
  `scripts/tlamc.sh check` for each scenario and each rule turned off. It prints `holds`, `cex` or `error`
  (see "Replay a trace and read the verdict"). Run the scripts from this skill's directory. `compile` is
  the conversion: `quint compile --target tlaplus` prints Apalache's TLA+, `scripts/unprime-inits.awk`
  turns its init actions into initial predicates, and `scripts/apa2tlamc.py` rewrites what tla-mc
  rejects (Apalache's `:=`, `ApaFoldSet`, `SetAsFun`). A model that uses another Apalache operator, such
  as a fold over a list (`ApaFoldSeqLeft`), fails there: use a set, or extend the rewrite.
- **Prefer tla-mc for the routine checks; consider one TLC run before a release.** On 2026-11-29 tla-mc
  checked 38 million distinct states in 60 s on maq's first model, where TLC checked about 0.5 million a
  minute. tla-mc is much younger (v0.3.0), though, and the module it reads has been rewritten from
  Apalache's TLA+ (`scripts/apa2tlamc.py`): a fold whose result depends on the visiting order can differ
  from TLC. So before a release it is worth running the same rows once with `quint verify
  --backend=tlc` and comparing verdicts and distinct states; treat a divergence as a finding.
- **Model checking can take long: keep it out of CI unless the repo asks for it.** Run the checks by
  hand when the model or the code it governs changes, and record the verdicts and distinct states next
  to the model.
- **Quint's own trace** of a violation comes from `quint verify` or `quint run`, not from tla-mc.

## Rebuild the trace prefix

When a disabled rule looks redundant, work back from the wrong outcome to the first decision that makes it possible. Which facts must the system already have seen? An attempt already charged, a pointer already written or a reply already lost can change the meaning of the next transition.

Build an `init` aimed at the state reached after that prefix. Justify that it is reachable, with a trace from the normal initial state or with the sequence of transitions that produces it. Keep the persistent state, the observations and the counters consistent with each other. Leave to `step` the choice of the orders and faults that are still possible. With TLC, record the initialisation, the enabled transitions and the bounds in effect: the exhaustive verdict holds only inside that perimeter.

## Make counterexamples distinguishable

For each variant, describe both **the fact that identifies it** and **the property it must violate**. With the rule on, check the property in the scenario; with the rule off, ask the checker for exactly that counterexample. If an error flag persists in the state, check that the distinguishing fact holds at the moment of the error, or stays stable along the trace.

In a temporary copy, exclude the requested variant and leave the neighbouring one reachable. The check that asks for the first must now fail, because its counterexample is missing; the other must still pass. When two cases produce the same error label, follow the [H11 example](references/h11.md).

## Use the guards for the stall property too

When several components act on the same state, a useful structure in Quint is one `var sys: State` in the module that composes the actions. The components expose pure functions for the guard and for the effect. The action applies the effect to `sys` when the guard allows it.

For the stall property, reuse the guards of the actions that count as progress. If an action can leave every relevant fact unchanged, check its effect too: for example, a poll that is always enabled counts as progress only when it changes the backend's decision or assigns work. State which terminal states are acceptable. This property finds unwanted quiescence; cycles of always-enabled actions need a dedicated check.

## Replay a trace and read the verdict

For a simulated counterexample, keep the model commit, the Quint version, the backend, the flags, `init`, `step`, the invariant, the depth and **the seed of the trace that violates the property**. With the Rust backend, replay the seed the simulator printed with `--max-samples=1` and the same `--max-steps`. Compare the case and the property you observe before you record it as a replay. A change to the model changes the random choices, so the seeds are searched again: tests and documents read a seed from the repo's rule script (`rules.sh` there), never a copy of it. A fast replay checks that one trace; a search over many traces and a TLC exploration have different coverage.

The verification command must tell three outcomes apart:

| Outcome | Evidence required |
|---|---|
| Property holds within the bounds | Normal exit and an explicit completion verdict for the requested check. |
| Expected counterexample | The exit code the backend/version in use gives for a violation, a violation verdict, and a match of the requested property and variant. |
| Error or inconclusive | A timeout, a process error, or a mismatch between exit code and verdict makes the command fail. |

Also test a checker error on a case that should come out clean: the command must propagate the failure.

Send Quint's own output to a file (`quint ... >"$log" 2>&1`) and read the file; never let quint write to a pipe or `$(...)`. Quint is a Node program: on macOS its writes to a pipe are asynchronous, and it calls `process.exit` right after the verdict, so a trace longer than the pipe buffer (64 KiB) is cut there, the verdict can be lost, and stderr's `error: Invariant violated` can land on the end of a half-written trace line. It shows only under load, when the reader is slow (#215). Node writes to a file synchronously. Do not loosen the verdict match instead: a truncated output is not a verdict.

## Make the checks fast enough to run

Measure before you change a bound: on an idle machine, record the seconds and the distinct states of each run. Check with `ps` that no other worktree runs Quint or TLC; a busy machine skews every time.

**Make time relative.** An absolute clock bounded at `MAX_T` multiplies every state by each tick and
still covers only runs up to that bound. Store each timer as an age in ticks that stops growing at the
longest interval a guard reads; one tick action ages them all. maq's control model went from 38.4 to
1.3 million distinct states, with every run length covered (2026-11-29). A timer read only as "at least
N ticks ago" needs no value above N.

**Shrink the state before you shrink a bound.** A variable that keeps growing across a reset multiplies the distinct states when nothing can read its old value after the reset: TLC counts the same behaviour once for each value. Find every reader of the variable. If the reset empties every reader, reset the variable with them: the verdicts stay the same, and only the count of states falls. Example: the agent generation `ag.gen` went on across boots. Only the helper's `deliver` reads it, against the client of a queued request, and a boot empties the helper's queue and job. Starting it again at each boot took `marks-np05` from 30.3 to 9.2 million distinct states (#124). Write the argument next to the change (who reads the variable, and why no reader survives the reset), then check that every verdict and replay is unchanged. Repeat the reader search after every merge that changes the model. A field that only records history, such as the label of the last action, costs states in the same way: keep it only when a guard or a witness reads it.

Most of a small TLC run is startup, not model checking. One `quint verify --backend=tlc` spends about 4 s parsing and type checking, 12–16 s flattening and 5 s in Apalache before TLC starts, so a scenario with a thousand states costs about 20 s. Merging two small scenarios saves one startup, not model checking time.

- **Compile once, then run TLC directly.** `quint compile main.qnt --target tlaplus` prints one module with every operator, which serves every scenario of the same flag set. Run `java -cp <apalache.jar> tlc2.TLC -deadlock -workers N -config <cfg> main.tla` with a cfg of `INIT`, `NEXT` and `INVARIANT`, the arguments `quint verify` gives TLC. Apalache prints every init except the one given to `--init` as `sys' := e`: rewrite those to `sys = e` (`scripts/unprime-inits.awk`), and refuse the module when a step names an init. This took `check.sh tlc` from 157 s to 97 s with the same distinct states for every run (#124); the small runs went from 17–45 s to 1–5 s. Keep `quint verify` where you need Quint's trace of a violation.
- **One compile serves every flag set too: turn a rule off in the checker's cfg.** A `pure val` flag survives the compile as a definition (`H4_ONE_COUNT == TRUE`), so `CONSTANT H4_ONE_COUNT = FALSE` in the cfg overrides it, in TLC and in tla-mc. Add every invariant the runs need to `main.qnt` before the compile. On 2026-11-27 this gave the per-flag-set verdict and distinct states on every `tlc` line of `rules.sh` and every bounded space of their (flags, init, step) (nand-update-agent's `models/measure.py override`, #138), and the table's 59 compiles became one. Re-run that gate when a flag stops being a plain boolean `pure val`. The daily checks run tla-mc on that module (`scripts/tlamc.sh` here); TLC stays the reference before a `v*` tag (#288).

- **Run independent checks in a few parallel lanes, not all at once.** Give the longest run a lane of its own, give the other large runs fewer TLC workers (`--tlc-config` with `{"workers": N}`), and run the small ones one after the other in the remaining lanes. Ten runs at once compete for the cores and slow down the run that sets the time.
- **Give every parallel `quint verify` its own `--server-endpoint=localhost:<port>`, below 32768.** Without it every run uses Apalache's port 8822, also across worktrees: the run that started the server kills it on exit, and the others fail with `error: error` instead of a verdict. Above 32768 the operating system hands ports to outgoing connections, and the server can fail with «Address already in use». Do not derive the port from the process id alone: two checks whose ids map to the same port collide. Hold the block with an atomic lock (a `mkdir` lock directory naming its pid, as nand-update-agent's `models/ports.sh` does). Take over the block of a holder that died only when no process still carries one of its ports: quint and its Apalache server outlive a shell killed alone with `kill -9`. Reclaim a lock left without its pid file after a minute, or a kill at that instant loses the block.
- **ParallelGC did not help** (same TLC time on 30 million states). To try it, set both `JAVA_TOOL_OPTIONS` and `JVM_GC_ARGS` to `-XX:+UseParallelGC`; otherwise Apalache's launcher selects two collectors and fails.

In a check script, read a verdict with `grep … >/dev/null`, not `printf "$out" | grep -q …`: `grep -q` exits at the first match, and `printf` fails with `Broken pipe` on long outputs. When you wait for other runs with `ps | grep`, keep the pattern out of your own command line, or the loop finds itself and never ends.
