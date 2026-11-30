# maq

The machine-wide queue for long commands on one Mac, and its client `q` in `alvistar/guardrails`.

## Queue

**Queue**:
The one machine-wide line of waiting long commands, shared by every repo and every agent; it has no named groups or slots.
_Avoid_: group, pool, slot, lane

**Static budget**:
The rejected rule that a fixed number of concurrent runs × the peak memory of one run fits in RAM.

**Admission**:
The choice to start a waiting job of the queue now, or to keep it waiting.
_Avoid_: governor

**Grant**:
The queue's answer "start now" to one waiting job; the caller then starts the command itself, and the queue watches it.
_Avoid_: lease, ticket, slot

**Memory request**:
The memory a caller declares for its job when it queues it; admission reserves it in the memory budget.
_Avoid_: hint, declared peak, requirement

**Reservation**:
The part of the memory budget that one running or frozen job holds: its memory request, or the memory it uses when that is larger.
_Avoid_: allocation, quota

**Pressure gate**:
The part of admission that starts no job while memory pressure is high.
_Avoid_: throttle

**Memory budget**:
The fixed, configured memory that all running and frozen jobs of the queue together may reserve.
_Avoid_: learned cap, cap

**Brake**:
The part that authorizes freezing the newest running queue job under memory pressure while protecting the oldest. It leaves kills to the cliff.
_Avoid_: throttle, oomd

**Profile**:
A named set of the memory budget and of the pressure gate's and the brake's thresholds, chosen for the whole daemon: `cautious`, `balanced` or `packed`.
_Avoid_: mode, preset

**Orphan**:
A running job of the queue whose caller has gone without saying it ended; it keeps its reservation while its processes live, and nobody restarts it.
_Avoid_: zombie, lost job

**Cliff**:
The point where swap or the memory compressor is nearly full and macOS is about to kill processes; the only point where the queue kills one of its jobs.
_Avoid_: overdue, timeout

**Authorization**:
The daemon's order to the `maq run` that owns a job to freeze, resume or kill that job's group; it expires one tick after it is sent, and a `maq run` that has not acknowledged it by then is dropped as a lost client.
_Avoid_: command, lease

**Held kill**:
An expired cliff kill that its paused `maq run` may still deliver; the cliff kills no other job until that owner redeclares or the group is gone.
_Avoid_: pending kill, lock

## Daemon log

**Armed**:
The state in which the daemon logs every tick, because memory pressure is up, the memory compressor is past its configured share, a job is frozen, or the cliff is near; outside it the daemon logs only a periodic snapshot.
_Avoid_: verbose mode, debug mode
