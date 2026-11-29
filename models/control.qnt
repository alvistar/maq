// Brake and cliff authorization between `maq daemon` and the `maq run` clients (#7).
//
// One state variable `sys`; every initial action is named init*; each rule of the contract is a
// `pure val` switch that its guard reads, so a check can turn it off (quint-modelling skill).
//
// Abstractions:
// - The prepare/ready handshake is folded into `authorize`: a prepare never signals, and a client
//   paused after `group_ready` is the same as a client paused after the authorization was sent.
// - A job's start order is its id: job 1 is the oldest.
// - Time is relative. Every timer is an age in ticks that stops growing at CAP, the longest
//   interval any rule reads, so the clock adds no states and every run length is covered. One
//   tick of the daemon advances every age at once: the shared monotonic clock.
// - A client applies an action in two steps, `clientRead` (the expiry check) and `clientSignal`
//   (the kill(2) call), so a pause can fall between them: the residual window of decision A.
// - A connection holds at most one unread authorization: the daemon authorizes one action at a
//   time, and a client reconnects only once it has read everything sent before the close.
module control {
  // ---- rules of the contract -------------------------------------------------------------------
  // The daemon expires an unacknowledged authorization and drops that client's connection.
  pure val EXPIRY = true
  // `maq run` refuses an action it reads at or after its expiry.
  pure val CLIENT_CHECK = true
  // After an expired cliff kill, no other kill until its owner reconnects or its group is gone;
  // that later observation restarts the kill interval.
  pure val KILL_HOLD = true

  // ---- bounds ----------------------------------------------------------------------------------
  pure val JOBS = Set(1, 2, 3)
  pure val EXPIRES_AFTER = 1
  pure val KILL_GAP = 2
  pure val CAP = KILL_GAP
  pure val MAX_PAUSES = 1
  pure val NONE = 0

  pure def older(age: int): int = if (age < CAP) age + 1 else CAP

  // ---- state -----------------------------------------------------------------------------------
  // grp: the kernel's view of the job's process group: "run", "stop" or "dead".
  // rec: the daemon's record. kind "running" (owned by a connected client), "orphan" (no owner) or
  //      "none" (retired); frz: the daemon counts it frozen; conn: the daemon's end is open.
  type Record = { kind: str, frz: bool, conn: bool }
  // The one unread authorization of a connection, and its age.
  type Inbox = { full: bool, act: str, age: int }
  // sig: the action the client checked and is about to apply ("none" when idle), sigAge its age.
  type Client = { inbox: Inbox, eof: bool, paused: bool, sig: str, sigAge: int }
  type Ack = { j: int, act: str, applied: bool }
  type Pending = { active: bool, j: int, act: str, age: int }
  type State = {
    pressure: str,
    grp: int -> str,
    rec: int -> Record,
    cl: int -> Client,
    acks: Set[Ack],
    pend: Pending,
    // ticks since the daemon last counted a kill, and since a queue kill last reached the kernel
    killAge: int,
    deliveredAge: int,
    killHold: int,
    pauses: int,
    viol: Set[str],
  }

  var sys: State

  pure val idle: Pending = { active: false, j: NONE, act: "none", age: 0 }
  pure val empty: Inbox = { full: false, act: "none", age: 0 }

  // ---- daemon selection ------------------------------------------------------------------------
  def live(st: State): Set[int] = JOBS.filter(j => st.rec.get(j).kind == "running")
  def oldestOf(s: Set[int]): int = s.fold(NONE, (m, j) => if (m == NONE or j < m) j else m)
  def newestOf(s: Set[int]): int = s.fold(NONE, (m, j) => if (j > m) j else m)
  def oldest(st: State): int = oldestOf(live(st))
  def owned(st: State, j: int): bool = st.rec.get(j).kind == "running" and st.rec.get(j).conn

  def freezeTarget(st: State): int =
    newestOf(JOBS.filter(j => owned(st, j) and not(st.rec.get(j).frz) and j != oldest(st)))
  def resumeTarget(st: State): int =
    oldestOf(JOBS.filter(j => owned(st, j) and st.rec.get(j).frz))
  def killTarget(st: State): int =
    newestOf(JOBS.filter(j => owned(st, j) and j != oldest(st)))

  def desired(st: State): (int, str) =
    if (st.pressure == "cliff"
        and st.killAge >= KILL_GAP
        and (not(KILL_HOLD) or st.killHold == NONE)
        and killTarget(st) != NONE)
      (killTarget(st), "kill")
    else if (st.pressure == "high" and freezeTarget(st) != NONE)
      (freezeTarget(st), "stop")
    else if (st.pressure == "calm" and resumeTarget(st) != NONE)
      (resumeTarget(st), "cont")
    else (NONE, "none")

  // The daemon closes the client's connection and keeps what an unacknowledged action may have done.
  def expire(st: State): State =
    val p = st.pend
    val r = st.rec.get(p.j)
    val c = st.cl.get(p.j)
    { ...st,
      pend: idle,
      rec: st.rec.set(p.j, { kind: "orphan", frz: r.frz or p.act == "stop", conn: false }),
      cl: st.cl.set(p.j, { ...c, eof: true }),
      acks: st.acks.filter(a => a.j != p.j),
      killAge: if (p.act == "kill") 0 else st.killAge,
      killHold: if (p.act == "kill") p.j else st.killHold,
    }

  // ---- actions ---------------------------------------------------------------------------------
  action initControl = sys' = {
    pressure: "calm",
    grp: JOBS.mapBy(_ => "run"),
    rec: JOBS.mapBy(_ => { kind: "running", frz: false, conn: true }),
    cl: JOBS.mapBy(_ => { inbox: empty, eof: false, paused: false, sig: "none", sigAge: 0 }),
    acks: Set(),
    pend: idle,
    killAge: CAP,
    deliveredAge: CAP,
    killHold: NONE,
    pauses: 0,
    viol: Set(),
  }

  // The daemon's tick: every age grows, and an expiry falls due on the tick that reaches it.
  action tick = {
    val aged = { ...sys,
      pend: { ...sys.pend, age: older(sys.pend.age) },
      cl: JOBS.mapBy(j => {
        val c = sys.cl.get(j)
        { ...c, inbox: { ...c.inbox, age: older(c.inbox.age) }, sigAge: older(c.sigAge) }
      }),
      killAge: older(sys.killAge),
      deliveredAge: older(sys.deliveredAge),
    }
    sys' = if (EXPIRY and aged.pend.active and aged.pend.age >= EXPIRES_AFTER) expire(aged) else aged
  }

  action authorize = all {
    not(sys.pend.active),
    val d = desired(sys)
    all {
      d._1 != NONE,
      val c = sys.cl.get(d._1)
      val guarded = if (d._2 != "cont" and d._1 == oldest(sys)) Set("oldest") else Set()
      sys' = { ...sys,
        pend: { active: true, j: d._1, act: d._2, age: 0 },
        cl: sys.cl.set(d._1, { ...c, inbox: { full: true, act: d._2, age: 0 } }),
        viol: sys.viol.union(guarded),
      },
    },
  }

  // The daemon reads one acknowledgement. One from an earlier connection was dropped at expiry.
  action daemonAck = all {
    sys.acks != Set(),
    nondet a = sys.acks.oneOf()
    val rest = { ...sys, acks: sys.acks.exclude(Set(a)) }
    val r = sys.rec.get(a.j)
    sys' = if (sys.pend.active and sys.pend.j == a.j and sys.pend.act == a.act) {
      val done = { ...rest, pend: idle }
      if (not(a.applied)) done
      else if (a.act == "stop") { ...done, rec: sys.rec.set(a.j, { ...r, frz: true }) }
      else if (a.act == "cont") { ...done, rec: sys.rec.set(a.j, { ...r, frz: false }) }
      else { ...done, killAge: 0 }
    } else rest,
  }

  // The daemon retires a record once the group is confirmed empty.
  action reap(j: int): bool = all {
    sys.rec.get(j).kind != "none",
    sys.grp.get(j) == "dead",
    not(sys.pend.active and sys.pend.j == j),
    val held = KILL_HOLD and sys.killHold == j
    sys' = { ...sys,
      rec: sys.rec.set(j, { kind: "none", frz: false, conn: false }),
      killHold: if (held) NONE else sys.killHold,
      killAge: if (held) 0 else sys.killAge,
    },
  }

  // `maq run` reads one authorization and checks its expiry.
  action clientRead(j: int): bool = all {
    val c = sys.cl.get(j)
    all {
      not(c.paused),
      c.sig == "none",
      c.inbox.full,
      val c2 = { ...c, inbox: empty }
      if (CLIENT_CHECK and c.inbox.age >= EXPIRES_AFTER)
        sys' = { ...sys,
          cl: sys.cl.set(j, c2),
          acks:
            if (sys.rec.get(j).conn) sys.acks.union(Set({ j: j, act: c.inbox.act, applied: false }))
            else sys.acks,
        }
      else
        sys' = { ...sys, cl: sys.cl.set(j, { ...c2, sig: c.inbox.act, sigAge: c.inbox.age }) },
    },
  }

  // `maq run` calls kill(2) for the action it checked. A pause before this step is the residual window.
  action clientSignal(j: int): bool = all {
    val c = sys.cl.get(j)
    all {
      not(c.paused),
      c.sig != "none",
      val g = sys.grp.get(j)
      val g2 =
        if (g == "dead") "dead"
        else if (c.sig == "stop") "stop"
        else if (c.sig == "cont") "run"
        else "dead"
      val killed = c.sig == "kill" and g != "dead"
      val late = if (c.sigAge >= EXPIRES_AFTER) Set("late-signal") else Set()
      val crowded = if (killed and sys.deliveredAge < KILL_GAP) Set("kill-spacing") else Set()
      sys' = { ...sys,
        grp: sys.grp.set(j, g2),
        cl: sys.cl.set(j, { ...c, sig: "none" }),
        acks:
          if (sys.rec.get(j).conn) sys.acks.union(Set({ j: j, act: c.sig, applied: g != "dead" }))
          else sys.acks,
        deliveredAge: if (killed) 0 else sys.deliveredAge,
        viol: sys.viol.union(late).union(crowded),
      },
    },
  }

  // `maq run` reads the end of its connection: it thaws its group and redeclares (#6). A dead
  // group has nothing to redeclare: its record stays until `reap`, as in the code.
  action clientReconnect(j: int): bool = all {
    val c = sys.cl.get(j)
    all {
      not(c.paused),
      c.eof,
      not(c.inbox.full),
      c.sig == "none",
      val g = sys.grp.get(j)
      val held = KILL_HOLD and sys.killHold == j and g != "dead"
      sys' = { ...sys,
        grp: sys.grp.set(j, if (g == "stop") "run" else g),
        rec: sys.rec.set(j, if (g == "dead") sys.rec.get(j) else { kind: "running", frz: false, conn: true }),
        cl: sys.cl.set(j, { ...c, eof: false }),
        killHold: if (held) NONE else sys.killHold,
        killAge: if (held) 0 else sys.killAge,
      },
    },
  }

  // Something stops `maq run` itself (kill -STOP, a debugger, a page fault under heavy swap).
  action pause(j: int): bool = all {
    sys.pauses < MAX_PAUSES,
    not(sys.cl.get(j).paused),
    sys' = { ...sys, pauses: sys.pauses + 1, cl: sys.cl.set(j, { ...sys.cl.get(j), paused: true }) },
  }

  action unpause(j: int): bool = all {
    sys.cl.get(j).paused,
    sys' = { ...sys, cl: sys.cl.set(j, { ...sys.cl.get(j), paused: false }) },
  }

  action setPressure = {
    nondet p = Set("calm", "high", "cliff").oneOf()
    all { p != sys.pressure, sys' = { ...sys, pressure: p } }
  }

  action step = {
    nondet j = JOBS.oneOf()
    any {
      tick, authorize, daemonAck, setPressure,
      reap(j), clientRead(j), clientSignal(j), clientReconnect(j), pause(j), unpause(j),
    }
  }

  // ---- properties ------------------------------------------------------------------------------
  // A live group always has a record, so its reservation is held (SPEC §10).
  val reservationHeld = JOBS.forall(j => sys.grp.get(j) == "dead" or sys.rec.get(j).kind != "none")
  // No authorization outlives its expiry: one paused client cannot stall the others (#7).
  // Aging and expiry share one tick, so no state may show a pending action that old.
  val noStall = not(sys.pend.active and sys.pend.age >= EXPIRES_AFTER)
  // Two queue kills that reach the kernel are at least one cliff interval apart (SPEC §11).
  val killSpacing = not(sys.viol.contains("kill-spacing"))
  // The daemon never authorizes freezing or killing its oldest running job (SPEC §10, §11). The
  // targets already leave the oldest out, so no rule switch breaks it: it guards later changes.
  val oldestProtected = not(sys.viol.contains("oldest"))
  // No client applies an action at or after its expiry.
  val noLateSignal = not(sys.viol.contains("late-signal"))

  val safe = reservationHeld and noStall and killSpacing and oldestProtected
}
