// Brake and cliff authorization between `maq daemon` and the `maq run` clients (#7).
//
// One state variable `sys`; every initial action is named init*; each rule of the contract is a
// `pure val` switch that its guard reads, so a check can turn it off (quint-modelling skill).
//
// Abstractions:
// - The prepare/ready handshake is folded into `authorize`: a prepare never signals, and a client
//   paused after `group_ready` is the same as a client paused after the authorization was sent.
// - A job's start order is its id: job 1 is the oldest.
// - The clock is one tick per `tick`, shared by both processes (the shared monotonic clock).
// - A client applies an action in two steps, `clientRead` (the expiry check) and `clientSignal`
//   (the kill(2) call), so a pause can fall between them: the residual window of decision A.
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
  pure val MAX_T = 7
  pure val EXPIRES_AFTER = 1
  pure val KILL_GAP = 2
  pure val MAX_PAUSES = 1
  pure val NONE = 0

  // ---- state -----------------------------------------------------------------------------------
  // grp: the kernel's view of the job's process group: "run", "stop" or "dead".
  // rec: the daemon's record. kind "running" (owned by a connected client), "orphan" (no owner) or
  //      "none" (retired); frz: the daemon counts it frozen; conn: the daemon's end is open.
  type Record = { kind: str, frz: bool, conn: bool }
  type Msg = { act: str, exp: int }
  // sig: the action the client checked and is about to apply ("none" when idle).
  type Client = { inbox: List[Msg], eof: bool, paused: bool, sig: str, sigExp: int }
  type Ack = { j: int, act: str, applied: bool }
  type Pending = { active: bool, j: int, act: str, exp: int }
  type State = {
    now: int,
    pressure: str,
    grp: int -> str,
    rec: int -> Record,
    cl: int -> Client,
    acks: Set[Ack],
    pend: Pending,
    lastKill: int,
    lastKillDelivered: int,
    killHold: int,
    pauses: int,
    viol: Set[str],
  }

  var sys: State

  pure val idle: Pending = { active: false, j: NONE, act: "none", exp: 0 }

  // ---- daemon selection ------------------------------------------------------------------------
  def live(st: State): Set[int] = JOBS.filter(j => st.rec.get(j).kind == "running")
  def oldest(st: State): int = live(st).fold(NONE, (m, j) => if (m == NONE or j < m) j else m)
  def owned(st: State, j: int): bool = st.rec.get(j).kind == "running" and st.rec.get(j).conn
  def newestOf(s: Set[int]): int = s.fold(NONE, (m, j) => if (j > m) j else m)
  def oldestOf(s: Set[int]): int = s.fold(NONE, (m, j) => if (m == NONE or j < m) j else m)

  def freezeTarget(st: State): int =
    newestOf(JOBS.filter(j => owned(st, j) and not(st.rec.get(j).frz) and j != oldest(st)))
  def resumeTarget(st: State): int =
    oldestOf(JOBS.filter(j => owned(st, j) and st.rec.get(j).frz))
  def killTarget(st: State): int =
    newestOf(JOBS.filter(j => owned(st, j) and j != oldest(st)))

  def desired(st: State): (int, str) =
    if (st.pressure == "cliff"
        and st.now - st.lastKill >= KILL_GAP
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
      lastKill: if (p.act == "kill") st.now else st.lastKill,
      killHold: if (p.act == "kill") p.j else st.killHold,
    }

  def expireDue(st: State): bool = EXPIRY and st.pend.active and st.now >= st.pend.exp

  // ---- actions ---------------------------------------------------------------------------------
  action initControl = sys' = {
    now: 0,
    pressure: "calm",
    grp: JOBS.mapBy(_ => "run"),
    rec: JOBS.mapBy(_ => { kind: "running", frz: false, conn: true }),
    cl: JOBS.mapBy(_ => { inbox: List(), eof: false, paused: false, sig: "none", sigExp: 0 }),
    acks: Set(),
    pend: idle,
    lastKill: -KILL_GAP,
    lastKillDelivered: -KILL_GAP,
    killHold: NONE,
    pauses: 0,
    viol: Set(),
  }

  // The daemon's tick: the clock advances, and an expiry falls due on the tick that reaches it.
  action tick = all {
    sys.now < MAX_T,
    val moved = { ...sys, now: sys.now + 1 }
    sys' = if (expireDue(moved)) expire(moved) else moved,
  }

  action authorize = all {
    not(sys.pend.active),
    val d = desired(sys)
    all {
      d._1 != NONE,
      val c = sys.cl.get(d._1)
      sys' = { ...sys,
        pend: { active: true, j: d._1, act: d._2, exp: sys.now + EXPIRES_AFTER },
        cl: sys.cl.set(d._1, { ...c, inbox: c.inbox.append({ act: d._2, exp: sys.now + EXPIRES_AFTER }) }),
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
      else { ...done, lastKill: sys.now }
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
      lastKill: if (held) sys.now else sys.lastKill,
    },
  }

  // `maq run` reads one authorization and checks its expiry.
  action clientRead(j: int): bool = all {
    val c = sys.cl.get(j)
    all {
      not(c.paused),
      c.sig == "none",
      c.inbox.length() > 0,
      val m = c.inbox.head()
      val c2 = { ...c, inbox: c.inbox.tail() }
      if (CLIENT_CHECK and sys.now >= m.exp)
        sys' = { ...sys,
          cl: sys.cl.set(j, c2),
          acks: if (sys.rec.get(j).conn) sys.acks.union(Set({ j: j, act: m.act, applied: false })) else sys.acks,
        }
      else
        sys' = { ...sys, cl: sys.cl.set(j, { ...c2, sig: m.act, sigExp: m.exp }) },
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
      val late = if (sys.now >= c.sigExp) Set("late-signal") else Set()
      val crowded =
        if (c.sig == "kill" and g != "dead" and sys.now - sys.lastKillDelivered < KILL_GAP)
          Set("kill-spacing")
        else Set()
      sys' = { ...sys,
        grp: sys.grp.set(j, g2),
        cl: sys.cl.set(j, { ...c, sig: "none" }),
        acks: if (sys.rec.get(j).conn) sys.acks.union(Set({ j: j, act: c.sig, applied: g != "dead" })) else sys.acks,
        lastKillDelivered: if (c.sig == "kill" and g != "dead") sys.now else sys.lastKillDelivered,
        viol: sys.viol.union(late).union(crowded),
      },
    },
  }

  // `maq run` reads the end of its connection: it thaws its group and redeclares (#6).
  action clientReconnect(j: int): bool = all {
    val c = sys.cl.get(j)
    all {
      not(c.paused),
      c.eof,
      c.inbox.length() == 0,
      c.sig == "none",
      val g = sys.grp.get(j)
      val held = KILL_HOLD and sys.killHold == j
      sys' = { ...sys,
        grp: sys.grp.set(j, if (g == "stop") "run" else g),
        rec: sys.rec.set(j, if (g == "dead") sys.rec.get(j) else { kind: "running", frz: false, conn: true }),
        cl: sys.cl.set(j, { ...c, eof: false }),
        killHold: if (held) NONE else sys.killHold,
        lastKill: if (held) sys.now else sys.lastKill,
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
  val noStall = not(sys.pend.active and sys.now > sys.pend.exp)
  // Two queue kills that reach the kernel are at least one cliff interval apart (SPEC §11).
  val killSpacing = not(sys.viol.contains("kill-spacing"))
  // No client applies an action at or after its expiry.
  val noLateSignal = not(sys.viol.contains("late-signal"))

  val safe = reservationHeld and noStall and killSpacing
}
