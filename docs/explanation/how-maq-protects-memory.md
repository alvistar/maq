# How maq protects memory

Several coding agents on one Mac each start a test suite, a build or a model checker. Each one alone
fits in RAM; together they do not. macOS then compresses memory, swaps, and at the end kills
processes it picks itself, often the editor or the agent. maq exists to stop that: one queue for
the whole Mac, which admits work by memory and backs off under pressure.

## The problem

A fixed limit on concurrent jobs does not work. "Four builds at most" is too many when four big
builds coincide and too few when they are small. macOS also has no per-process-tree memory cap that
a queue could set. What a queue can do is choose **when** each job starts, stop jobs for a while,
and, as a last resort, kill one of its own jobs before macOS kills something else.

## The approach: four layers

```
            maq run --mem 6G -- cmd
                     │
        ┌────────────▼────────────┐
        │ 1. Memory budget        │  does the request fit beside the other reservations?
        ├─────────────────────────┤
        │ 2. Pressure gate        │  is macOS under memory pressure right now?
        └────────────┬────────────┘
                     │ grant: the job runs
        ┌────────────▼────────────┐
        │ 3. Brake                │  pressure rose anyway: freeze the newest job
        ├─────────────────────────┤
        │ 4. Cliff                │  swap or compressor nearly full: kill one queue job
        └─────────────────────────┘
```

**1. Memory budget.** Each job declares a memory request with `--mem`. Its reservation is that
request, or its measured footprint when the job grows past it. A job starts only when its request
fits in the budget beside every other reservation. The budget is a share of RAM set by the profile.

**2. Pressure gate.** Requests are estimates, and other apps use memory too. So admission also
watches the ratio macOS uses for its own pressure colours: nc/c, uncompressed available pages over
pages held by the compressor. Activity Monitor's graph turns yellow when nc/c falls below 1.0, macOS
starts pressure-driven swap below about 0.67, and the graph turns red below about 0.52. When the
average of nc/c over a short window falls below the profile's threshold, nothing new starts. The
gate opens again only when nc/c stays above 1.25 for 10 s.

**3. Brake.** A running job can grow fast: on a 48 GiB Mac, nc/c fell from 1.0 to 0.67 in 1 to 2
seconds. When the average falls below the profile's freeze threshold, the brake stops (SIGSTOP) the
newest running job's process group. It keeps its memory and its reservation; it only stops using
more. One more freeze at most every 20 s, until only the oldest job runs. The oldest is never
frozen, so the queue always makes progress. When nc/c stays above 1.25, frozen jobs resume oldest
first, one every 20 s. A job frozen again soon after a resume waits twice as long the next time
(10, 20, 40, 80, at most 160 s), so the brake does not flap.

**4. Cliff.** When swap or the compressor is nearly full, macOS is about to kill processes. maq
kills one of its own jobs first: the newest frozen one, else the newest running one, never the
oldest. The `maq run` that owns it queues the command again at the head. A second kill of the same
command is final: `maq run` exits 137.

maq acts only on queue jobs. It never freezes or kills a process it did not start.

## Why the profiles look the way they do

The aim is to keep the Mac out of the red zone while letting it work in the yellow one. Yellow means
macOS is compressing, which costs a little CPU; red means it is out of room. A queue that stops at
yellow leaves most of the Mac idle.

- **The budget grows with the profile.** With a 50 % budget, load tests showed the queue stopping
  admission while the Mac was still green (nc/c about 6). The gate and the brake keep the Mac out
  of red, so the budget can be larger: 75 % for `balanced`, 90 % for `packed`.
- **The gate averages.** With a large budget, the kernel causes one-second dips of nc/c to about
  0.67 every 15 s or so, even on a green Mac. A gate that closed on one sample closed on each dip
  and held the queue at 26 GiB. Averaging over a few seconds ignores the dips and still closes on
  real pressure.
- **The brake has its own threshold.** `balanced` freezes at 0.67, where swap driven by pressure
  starts; `packed` at 0.6, just above red. `cautious` freezes at 1.0, as soon as the Mac turns
  yellow.

The freeze threshold is always below the 1.25 that resumes a job, so a resumed job never meets an
immediate freeze.

## Trade-offs

- **Requests are trusted.** A job that declares 2 GiB and grows to 20 GiB was admitted for 2 GiB.
  Its reservation follows its footprint each second, so no new job starts in the room it took, but
  the jobs already running must share what is left, and the brake may have to act. maq reports
  `maq: peak 20G > request 2G` at the end, so the request can be fixed.
- **Frozen is not free.** A frozen job keeps its memory. Freezing stops growth; it does not give
  memory back. Only the cliff does that.
- **Green does not mean no swap.** macOS compresses and swaps cold pages while the graph is green.
  maq reacts to pressure, not to swap.
- **Pressure from outside the queue.** When other apps cause the pressure, the gate stops new jobs
  and the brake freezes queue jobs, but neither can help the other apps. The cliff logs that pressure
  may come from outside the queue.
- **No state on disk.** After a daemon restart, each `maq run` reconnects and declares its job
  again. A job whose `maq run` is gone runs on unseen.

## Alternatives considered

The decisions and the rejected options are in the wayfinder map behind
[`SPEC.md`](../../SPEC.md): a static budget (a fixed count of runs times one peak), a CPU limit,
and per-process memory caps (macOS has none). Each section of `SPEC.md` links the ticket that holds
its reasons.

Related: [How to choose a profile](../how-to/choose-a-profile.md),
[configuration reference](../reference/config.md).
