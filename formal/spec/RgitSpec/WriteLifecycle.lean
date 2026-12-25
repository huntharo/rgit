import RgitSpec.Object

namespace RgitSpec.WriteLifecycle

open Object (ObjectsBeforeNames durable_growth)

inductive Phase where
  | idle | objectsWritten | locksHeld | casVerified | reflogAppended | published | synced | stopped
  deriving DecidableEq

/-- A complete serialized file with the roots its contents name. An absent ref
can be represented by `none` and no roots. Each run covers one publication. -/
structure Snapshot (Oid : Type) where
  bytes : Option (List UInt8)
  roots : List Oid

inductive Slot where
  | target | headGuard
  deriving DecidableEq

inductive LockAction where
  | publish | unlink

/-- A token denotes the identity of the created file for a slot, not its name. -/
structure LockUse where
  action : LockAction
  slot : Slot
  identity : Option Nat

structure Transaction (Oid : Type) where
  edge : Oid → Oid → Prop
  old : Snapshot Oid
  new : Snapshot Oid
  expected : Option (List UInt8)
  token : Slot → Nat
  logRef : Bool
  needsHead : Bool

structure State (Oid : Type) where
  phase : Phase
  durable : Oid → Prop
  visible : Snapshot Oid
  lock : Slot → Option Nat
  logged : Bool
  used : List LockUse

def initial (tx : Transaction Oid) (durable : Oid → Prop) (locks : Slot → Option Nat) :
    State Oid :=
  ⟨.idle, durable, tx.old, locks, false, []⟩

def owns (tx : Transaction Oid) (s : State Oid) (slot : Slot) : Prop :=
  s.lock slot = some (tx.token slot)

def readyLocks (tx : Transaction Oid) (s : State Oid) : Prop :=
  owns tx s .target ∧ (tx.needsHead = true → owns tx s .headGuard)

def setLock (s : State Oid) (slot : Slot) (id : Option Nat) : Slot → Option Nat :=
  fun atSlot => if atSlot = slot then id else s.lock atSlot

/-- The OS boundary must implement each ownership guard and lock effect as one
identity-preserving operation. The environment can replace any lock between
steps. A pinned identity cannot be reused by the environment. -/
inductive Step (tx : Transaction Oid) : State Oid → State Oid → Prop where
  | writeObjects {s : State Oid} {durable : Oid → Prop} :
    s.phase = .idle →
    (∀ object, s.durable object → durable object) →
    ObjectsBeforeNames tx.edge durable tx.new.roots →
    Step tx s { s with phase := .objectsWritten, durable := durable }
  | acquireHead {s : State Oid} :
    s.phase = .objectsWritten → tx.needsHead = true → s.lock .headGuard = none →
    Step tx s { s with lock := setLock s .headGuard (some (tx.token .headGuard)) }
  | acquireTarget {s : State Oid} :
    s.phase = .objectsWritten → s.lock .target = none →
    (tx.needsHead = true → owns tx s .headGuard) →
    Step tx s { s with phase := .locksHeld, lock := setLock s .target (some (tx.token .target)) }
  | compareAndSwap {s : State Oid} :
    s.phase = .locksHeld → readyLocks tx s → s.visible.bytes = tx.expected →
    Step tx s { s with phase := .casVerified }
  | appendReflog {s : State Oid} :
    s.phase = .casVerified → readyLocks tx s →
    Step tx s { s with phase := .reflogAppended, logged := tx.logRef }
  | publish {s : State Oid} :
    s.phase = .reflogAppended → readyLocks tx s →
    Step tx s { s with
      phase := .published
      visible := tx.new
      lock := setLock s .target none
      used := ⟨.publish, .target, s.lock .target⟩ :: s.used }
  | sync {s : State Oid} :
    s.phase = .published →
    Step tx s { s with phase := .synced }
  | stop {s : State Oid} :
    s.phase ≠ .published → s.phase ≠ .synced →
    Step tx s { s with phase := .stopped }
  | cleanup {s : State Oid} {slot : Slot} :
    (s.phase = .stopped ∨ s.phase = .synced ∨ s.phase = .published) →
    owns tx s slot →
    Step tx s { s with
      lock := setLock s slot none
      used := ⟨.unlink, slot, s.lock slot⟩ :: s.used }
  | foreignLock {s : State Oid} {slot : Slot} {replacement : Option Nat} :
    replacement ≠ some (tx.token slot) →
    Step tx s { s with lock := setLock s slot replacement }

inductive Run (tx : Transaction Oid) (start : State Oid) : State Oid → Prop where
  | start : Run tx start start
  | step : Run tx start s → Step tx s next → Run tx start next

def Prepared (phase : Phase) : Prop :=
  phase ≠ .idle ∧ phase ≠ .stopped

def Invariant (tx : Transaction Oid) (s : State Oid) : Prop :=
  ObjectsBeforeNames tx.edge s.durable tx.old.roots ∧
  (Prepared s.phase → ObjectsBeforeNames tx.edge s.durable tx.new.roots) ∧
  (s.visible = if s.phase = .published ∨ s.phase = .synced then tx.new else tx.old) ∧
  ∀ event ∈ s.used, event.identity = some (tx.token event.slot)

theorem step_preserves (step : Step tx st next) (inv : Invariant tx st) :
    Invariant tx next := by
  rcases inv with ⟨old, new, visible, owned⟩
  cases step with
  | writeObjects idle grows durable =>
    refine ⟨durable_growth grows old, fun _ => durable, ?_, owned⟩
    simpa [idle] using visible
  | acquireHead _ _ _ => exact ⟨old, new, visible, owned⟩
  | acquireTarget phase _ _ =>
    refine ⟨old, fun _ => new (by simp [Prepared, phase]), ?_, owned⟩
    simpa [phase] using visible
  | compareAndSwap phase _ _ =>
    refine ⟨old, fun _ => new (by simp [Prepared, phase]), ?_, owned⟩
    simpa [phase] using visible
  | appendReflog phase _ =>
    refine ⟨old, fun _ => new (by simp [Prepared, phase]), ?_, owned⟩
    simpa [phase] using visible
  | publish phase taken =>
    refine ⟨old, fun _ => new (by simp [Prepared, phase]), by simp, ?_⟩
    intro event member
    rcases List.mem_cons.mp member with head | tail
    · subst event
      exact taken.1
    · exact owned event tail
  | sync phase =>
    refine ⟨old, fun _ => new (by simp [Prepared, phase]), ?_, owned⟩
    simpa [phase] using visible
  | stop beforeRename beforeSync =>
    refine ⟨old, by simp [Prepared], ?_, owned⟩
    simpa [beforeRename, beforeSync] using visible
  | cleanup _ owner =>
    refine ⟨old, new, visible, ?_⟩
    intro event member
    rcases List.mem_cons.mp member with head | tail
    · subst event
      exact owner
    · exact owned event tail
  | foreignLock _ => exact ⟨old, new, visible, owned⟩

private theorem run_preserves {tx : Transaction Oid} {start s : State Oid}
    (initialSafe : Invariant tx start) (run : Run tx start s) : Invariant tx s := by
  induction run with
  | start => exact initialSafe
  | step _ step ih => exact step_preserves step ih

def Verified (phase : Phase) : Prop :=
  phase = .casVerified ∨ phase = .reflogAppended ∨ phase = .published ∨ phase = .synced

private theorem step_checks_expected (step : Step tx st next)
    (prior : Verified st.phase → tx.old.bytes = tx.expected)
    (visible : st.visible = if st.phase = .published ∨ st.phase = .synced then tx.new else tx.old)
    (verified : Verified next.phase) : tx.old.bytes = tx.expected := by
  cases step with
  | compareAndSwap phase _ matchesExpected =>
    have oldVisible : st.visible = tx.old := by simpa [phase] using visible
    exact oldVisible ▸ matchesExpected
  | appendReflog phase _ => exact prior (by simp [Verified, phase])
  | publish phase _ => exact prior (by simp [Verified, phase])
  | sync phase => exact prior (by simp [Verified, phase])
  | acquireHead _ _ _ | cleanup _ _ | foreignLock _ => exact prior verified
  | writeObjects _ _ _ | acquireTarget _ _ _ | stop _ _ => simp [Verified] at verified

theorem cas_before_publish {tx : Transaction Oid}
    (oldDurable : ObjectsBeforeNames tx.edge durable tx.old.roots)
    (run : Run tx (initial tx durable locks) s) :
    Verified s.phase → tx.old.bytes = tx.expected := by
  induction run with
  | start => simp [Verified, initial]
  | step run step ih =>
    have inv := run_preserves (by simp [Invariant, initial, Prepared, oldDurable]) run
    exact step_checks_expected step ih inv.2.2.1

/-- A process crash observes the visible file. The model also permits an
unsynced directory rename to be lost, leaving the whole old file. -/
inductive Crash (tx : Transaction Oid) (s : State Oid) : Snapshot Oid → Prop where
  | visible : Crash tx s s.visible
  | renameLost : s.phase = .published → Crash tx s tx.old

/-- After any prefix of the transition system, a crash leaves a whole old or
new file, all of its reachable objects durable, and a history containing only
publication/unlink operations on this transaction's own lock identities. -/
theorem crash_safety {tx : Transaction Oid} {s : State Oid}
    (oldDurable : ObjectsBeforeNames tx.edge durable tx.old.roots)
    (run : Run tx (initial tx durable locks) s) (crash : Crash tx s recovered) :
    ObjectsBeforeNames tx.edge s.durable recovered.roots ∧
    (recovered = tx.old ∨ recovered = tx.new) ∧
    ∀ event ∈ s.used, event.identity = some (tx.token event.slot) := by
  have inv := run_preserves (by simp [Invariant, initial, Prepared, oldDurable]) run
  rcases inv with ⟨old, new, visible, own⟩
  cases crash with
  | renameLost => exact ⟨old, Or.inl rfl, own⟩
  | visible =>
    by_cases published : s.phase = .published ∨ s.phase = .synced
    · simp only [published, ite_true] at visible
      rw [visible]
      exact ⟨new (by rcases published with h | h <;> simp [Prepared, h]), Or.inr rfl, own⟩
    · simp only [published, ite_false] at visible
      rw [visible]
      exact ⟨old, Or.inl rfl, own⟩

namespace Checkout

/-- Ordered path metadata for one worker. A removal has no blob. The
prospective index includes all stages, even for paths with no physical edit. -/
structure Edit (Oid : Type) where
  path : List UInt8
  blob : Option Oid
  safe : Prop
  unobstructed : Prop

def Clear (plan : List (Edit Oid)) : Prop :=
  ∀ e ∈ plan, e.safe ∧ e.unobstructed

inductive Stage (Oid : Type) where
  | planned
  | refused
  | ready (todo : List (Edit Oid))
  | writing (current : Edit Oid) (rest : List (Edit Oid))

/-- Metadata carries no bytes. Resolve one leaf, then release its payload
before advancing. The count records completed worktree mutations. -/
inductive Prefix (plan : List (Edit Oid)) : Stage Oid → Nat → Prop where
  | metadata : Prefix plan .planned 0
  | refuse : Prefix plan .planned 0 → ¬ Clear plan → Prefix plan .refused 0
  | check : Prefix plan .planned 0 → Clear plan → Prefix plan (.ready plan) 0
  | resolve : Prefix plan (.ready (e :: tail)) n → Prefix plan (.writing e tail) n
  | install : Prefix plan (.writing e tail) n → Prefix plan (.ready tail) (n + 1)

theorem preflight {plan : List (Edit Oid)} (blocked : ¬ Clear plan)
    (cut : Prefix plan stage n) :
    n = 0 ∧ (stage = .planned ∨ stage = .refused) := by
  induction cut with
  | metadata => exact ⟨rfl, Or.inl rfl⟩
  | refuse => exact ⟨rfl, Or.inr rfl⟩
  | check _ clear => exact (blocked clear).elim
  | resolve _ ih | install _ ih => simp at ih

def remaining : Stage Oid → Nat
  | .ready todo => todo.length
  | .writing _ tail => tail.length + 1
  | _ => 0

/-- Resolving the next blob does not count as completing a leaf. Only
installation advances the cursor, including deletion and empty-file edits. -/
theorem progress (cut : Prefix plan stage n)
    (started : stage ≠ .planned) (accepted : stage ≠ .refused) :
    n + remaining stage = plan.length := by
  induction cut with
  | metadata => exact (started rfl).elim
  | refuse => exact (accepted rfl).elim
  | check => simp [remaining]
  | resolve _ ih => exact ih (by simp) (by simp)
  | install _ ih =>
    have prior := ih (by simp) (by simp)
    simp only [remaining] at prior ⊢
    omega

inductive Name where
  | index | head | mergeState

/-- Each lock-and-rename has its own crash cut. The journal permits a
complete new index alongside a complete old HEAD until replay. A recovery
attempt uses the same ownership and CAS rules as the original publisher. -/
structure Publication (plan : List (Edit Oid)) (tx : Name → Transaction Oid)
    (name : Name) (s : State Oid) where
  stage : Stage Oid
  completed : Nat
  projected : Prefix plan stage completed
  checked : stage ≠ .planned
  accepted : stage ≠ .refused
  -- A merge journal may announce Applying before the first leaf.
  order : (s.phase = .published ∨ s.phase = .synced) →
    name ≠ .mergeState → stage = .ready []
  durable : Oid → Prop
  locks : Slot → Option Nat
  oldSafe : ObjectsBeforeNames (tx name).edge durable (tx name).old.roots
  run : Run (tx name) (initial (tx name) durable locks) s

theorem checked_before_publication (pub : Publication plan tx name s) :
    Clear plan := by
  have gate : ∀ {stage n}, Prefix plan stage n →
      stage ≠ .planned → stage ≠ .refused → Clear plan := by
    intro stage n cut
    induction cut with
    | metadata | refuse => simp
    | check _ clear => exact fun _ _ => clear
    | resolve _ ih | install _ ih => exact fun _ _ => ih (by simp) (by simp)
  exact gate pub.projected pub.checked pub.accepted

theorem complete_before_index_or_head (pub : Publication plan tx name s)
    (renamed : s.phase = .published ∨ s.phase = .synced)
    (target : name ≠ .mergeState) : pub.completed = plan.length := by
  have count := progress pub.projected pub.checked pub.accepted
  rw [pub.order renamed target] at count
  exact count

theorem whole_durable_cut (pub : Publication plan tx name s)
    (crash : Crash (tx name) s recovered) :
    (recovered = (tx name).old ∨ recovered = (tx name).new) ∧
    ObjectsBeforeNames (tx name).edge s.durable recovered.roots ∧
    (Verified s.phase → (tx name).old.bytes = (tx name).expected) := by
  have safe := crash_safety pub.oldSafe pub.run crash
  exact ⟨safe.2.1, safe.1, cas_before_publish pub.oldSafe pub.run⟩

theorem foreign_locks (pub : Publication plan tx name s)
    (crash : Crash (tx name) s recovered) (event : LockUse)
    (foreign : event.identity ≠ some ((tx name).token event.slot)) :
    event ∉ s.used := by
  intro used
  exact foreign ((crash_safety pub.oldSafe pub.run crash).2.2 event used)

/-- Even acquisition cannot displace a foreign owner. A changed foreign
identity can only be an independent environment step, which does not
advance publication, append a log, or perform cleanup. -/
theorem no_displacement {id : Nat} (step : Step tx s t)
    (held : s.lock slot = some id) (other : id ≠ tx.token slot) :
    t.lock slot = some id ∨
    ∃ replacement, replacement ≠ some (tx.token slot) ∧
      t = { s with lock := setLock s slot replacement } := by
  cases step with
  | acquireHead _ _ vacant =>
    cases slot <;> simp_all [setLock]
  | acquireTarget _ vacant _ =>
    cases slot <;> simp_all [setLock]
  | publish _ owner =>
    have own := owner.1
    cases slot <;> simp_all [owns, setLock]
  | @cleanup atSlot _ owner =>
    by_cases same : slot = atSlot
    · subst atSlot
      simp_all [owns]
    · exact Or.inl (by simp [setLock, same, held])
  | @foreignLock atSlot replacement foreign =>
    by_cases same : slot = atSlot
    · subst atSlot
      exact Or.inr ⟨replacement, foreign, rfl⟩
    · exact Or.inl (by simp [setLock, same, held])
  | _ => exact Or.inl held

end Checkout

namespace Plan

inductive ObjectAction (Oid : Type) where
  | install (oid : Oid)
  | require (oid : Oid)
  deriving DecidableEq

def ObjectAction.oid : ObjectAction Oid → Oid
  | .install oid => oid
  | .require oid => oid

inductive Target where
  | index
  | detachedHead
  | ref (name : List UInt8)
  deriving DecidableEq

inductive Publication (Oid : Type) where
  | index (expected : Option Oid)
  | detachedHead (expected : Option Oid) (new : Oid) (log : Bool)
  | ref (name : List UInt8) (expected : Option Oid) (new : Oid) (log : Bool)
      (requireHeadTarget : Bool)
  deriving DecidableEq

inductive Effect (Oid : Type) where
  | preflight
  | installObject (oid : Oid)
  | requireDurableObject (oid : Oid)
  | acquireHeadLock
  | readHeadTarget (name : List UInt8) (requireMatch : Bool)
  | acquireTargetLock (target : Target)
  | compareUnderLock (target : Target) (expected : Option Oid)
  | writeAndSyncLock (target : Target) (new : Option Oid)
  | confirmLockOwnership (target : Target)
  | appendAndSyncReflog (target : Target) (old : Option Oid) (new : Oid)
  | appendAndSyncHeadReflogIfMatched (old : Option Oid) (new : Oid)
  | renameOwnedLock (target : Target)
  | syncTargetDirectory (target : Target)
  | releaseHeadLock
  deriving DecidableEq

def Publication.target : Publication Oid → Target
  | .index _ => .index
  | .detachedHead _ _ _ => .detachedHead
  | .ref name _ _ _ _ => .ref name

def Publication.expected : Publication Oid → Option Oid
  | .index expected => expected
  | .detachedHead expected _ _ => expected
  | .ref _ expected _ _ _ => expected

def Publication.newOid : Publication Oid → Option Oid
  | .index _ => none
  | .detachedHead _ new _ => some new
  | .ref _ _ new _ _ => some new

def Publication.log : Publication Oid → Bool
  | .index _ => false
  | .detachedHead _ _ log => log
  | .ref _ _ _ log _ => log

def Publication.requireHeadTarget : Publication Oid → Bool
  | .ref _ _ _ _ req => req
  | _ => false

def Publication.needsHeadLock : Publication Oid → Bool
  | .ref _ _ _ log req => log || req
  | _ => false

def objectEffects : List (ObjectAction Oid) → List (Effect Oid)
  | [] => []
  | .install oid :: rest => .installObject oid :: .requireDurableObject oid :: objectEffects rest
  | .require oid :: rest => .requireDurableObject oid :: objectEffects rest

/-- Executable specification model of `rgit_kernel::write_plan::plan`. -/
def plan (supported : Bool) (validRef : Bool) (objects : List (ObjectAction Oid))
    (pub : Publication Oid) : Option (List (Effect Oid)) :=
  if !supported then
    none
  else if match pub with | .ref _ _ _ _ _ => !validRef | _ => false then
    none
  else
    let target := pub.target
    let expected := pub.expected
    let new := pub.newOid
    let log := pub.log
    let headLock := pub.needsHeadLock
    let objs := objectEffects objects ++ match new with
      | some oid => [.requireDurableObject oid]
      | none => []
    let headAcquire := match pub with
      | .ref name _ _ _ req =>
        if headLock then [.acquireHeadLock, .readHeadTarget name req] else []
      | _ => []
    let reflog := match log, new with
      | true, some oid =>
        .appendAndSyncReflog target expected oid ::
          (if headLock then [.appendAndSyncHeadReflogIfMatched expected oid] else [])
      | _, _ => []
    let headRelease := if headLock then [.releaseHeadLock] else []
    some (
      [.preflight] ++
      objs ++
      headAcquire ++
      [ .acquireTargetLock target
      , .compareUnderLock target expected
      , .writeAndSyncLock target new
      , .confirmLockOwnership target
      ] ++
      reflog ++
      [ .renameOwnedLock target
      , .syncTargetDirectory target
      ] ++
      headRelease
    )

private theorem not_mem_objectEffects_head (objects : List (ObjectAction Oid)) :
    Effect.acquireHeadLock ∉ objectEffects objects ∧
    Effect.releaseHeadLock ∉ objectEffects objects := by
  induction objects with
  | nil => simp [objectEffects]
  | cons a rest ih =>
    cases a <;> simp [objectEffects, ih]

/-- Unsupported writes refuse before emitting any effect, and HEAD lock
acquisition/release occur iff the publication targets a named ref with
reflog or HEAD-target matching enabled. -/
theorem plan_head_lock_contract (validRef : Bool) (objects : List (ObjectAction Oid))
    (pub : Publication Oid) :
    plan false validRef objects pub = none ∧
    ∀ effects, plan true true objects pub = some effects →
      (Effect.acquireHeadLock ∈ effects ↔ pub.needsHeadLock = true) ∧
      (Effect.releaseHeadLock ∈ effects ↔ pub.needsHeadLock = true) := by
  refine ⟨rfl, fun effects hPlan => ?_⟩
  have hObj := not_mem_objectEffects_head objects
  cases pub with
  | index expected =>
    simp only [plan, Publication.target, Publication.expected, Publication.newOid,
      Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
      ite_false, Option.some.injEq] at hPlan
    subst hPlan
    simp [Publication.needsHeadLock, hObj.1, hObj.2]
  | detachedHead expected new log =>
    cases log <;> (
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        ite_false, Option.some.injEq] at hPlan
      subst hPlan
      simp [Publication.needsHeadLock, hObj.1, hObj.2])
  | ref name expected new log req =>
    cases log <;> cases req <;> (
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_self, Bool.or_true, Bool.true_or, ite_false, ite_true,
        Option.some.injEq] at hPlan
      subst hPlan
      simp [Publication.needsHeadLock, hObj.1, hObj.2])

/-- Every emitted plan refines the `WriteLifecycle` state machine: executing
the planned phases from a clean initial state yields a valid `Run` reaching
`.synced`, with `visible = tx.new`, `logged = tx.logRef`, and every acquired
lock published or released. -/
theorem plan_refines_lifecycle {Oid : Type}
    (tx : Transaction Oid) (durable durableNew : Oid → Prop)
    (locks : Slot → Option Nat) (objects : List (ObjectAction Oid))
    (pub : Publication Oid)
    (hHead : tx.needsHead = pub.needsHeadLock)
    (hLog : tx.logRef = pub.log)
    (hExpected : tx.old.bytes = tx.expected)
    (hVacantTarget : locks .target = none)
    (hVacantHead : locks .headGuard = none)
    (hGrows : ∀ oid, durable oid → durableNew oid)
    (hNewDurable : Object.ObjectsBeforeNames tx.edge durableNew tx.new.roots) :
    ∃ effects final,
      plan true true objects pub = some effects ∧
      Run tx (initial tx durable locks) final ∧
      final.phase = .synced ∧
      final.visible = tx.new ∧
      final.logged = tx.logRef ∧
      final.lock .target = none ∧
      final.lock .headGuard = none := by
  have hPlanEq : ∃ effects, plan true true objects pub = some effects := by
    cases pub <;> simp [plan]
  rcases hPlanEq with ⟨effects, hPlan⟩
  let s0 := initial tx durable locks
  let s1 : State Oid := { s0 with phase := .objectsWritten, durable := durableNew }
  have r1 : Run tx s0 s1 :=
    Run.step Run.start (Step.writeObjects rfl hGrows hNewDurable)
  cases hNeed : tx.needsHead with
  | false =>
    let s2 : State Oid := { s1 with phase := .locksHeld, lock := setLock s1 .target (some (tx.token .target)) }
    have hLocks2 : readyLocks tx s2 := by
      refine ⟨by simp [owns, s2, setLock], fun h => by rw [hNeed] at h; exact Bool.noConfusion h⟩
    have r2 : Run tx s0 s2 :=
      Run.step r1 (Step.acquireTarget rfl hVacantTarget (fun h => by rw [hNeed] at h; exact Bool.noConfusion h))
    let s3 : State Oid := { s2 with phase := .casVerified }
    have r3 : Run tx s0 s3 :=
      Run.step r2 (Step.compareAndSwap rfl hLocks2 hExpected)
    let s4 : State Oid := { s3 with phase := .reflogAppended, logged := tx.logRef }
    have r4 : Run tx s0 s4 :=
      Run.step r3 (Step.appendReflog rfl hLocks2)
    let s5 : State Oid := { s4 with
      phase := .published
      visible := tx.new
      lock := setLock s4 .target none
      used := ⟨.publish, .target, s4.lock .target⟩ :: s4.used }
    have r5 : Run tx s0 s5 :=
      Run.step r4 (Step.publish rfl hLocks2)
    let s6 : State Oid := { s5 with phase := .synced }
    have r6 : Run tx s0 s6 :=
      Run.step r5 (Step.sync rfl)
    refine ⟨effects, s6, hPlan, r6, rfl, rfl, rfl, ?_, ?_⟩
    · simp [s6, s5, setLock]
    · simp [s6, s5, s4, s3, s2, s1, s0, initial, setLock, hVacantHead]
  | true =>
    let s1h : State Oid := { s1 with lock := setLock s1 .headGuard (some (tx.token .headGuard)) }
    have r1h : Run tx s0 s1h :=
      Run.step r1 (Step.acquireHead rfl hNeed hVacantHead)
    let s2 : State Oid := { s1h with phase := .locksHeld, lock := setLock s1h .target (some (tx.token .target)) }
    have hTargetVacant : s1h.lock .target = none := by
      simp [s1h, s1, s0, initial, setLock, hVacantTarget]
    have hHeadOwned : owns tx s1h .headGuard := by
      simp [owns, s1h, setLock]
    have r2 : Run tx s0 s2 :=
      Run.step r1h (Step.acquireTarget rfl hTargetVacant (fun _ => hHeadOwned))
    have hLocks2 : readyLocks tx s2 := by
      refine ⟨by simp [owns, s2, setLock], fun _ => by simp [owns, s2, s1h, setLock]⟩
    let s3 : State Oid := { s2 with phase := .casVerified }
    have r3 : Run tx s0 s3 :=
      Run.step r2 (Step.compareAndSwap rfl hLocks2 hExpected)
    let s4 : State Oid := { s3 with phase := .reflogAppended, logged := tx.logRef }
    have r4 : Run tx s0 s4 :=
      Run.step r3 (Step.appendReflog rfl hLocks2)
    let s5 : State Oid := { s4 with
      phase := .published
      visible := tx.new
      lock := setLock s4 .target none
      used := ⟨.publish, .target, s4.lock .target⟩ :: s4.used }
    have r5 : Run tx s0 s5 :=
      Run.step r4 (Step.publish rfl hLocks2)
    let s6 : State Oid := { s5 with phase := .synced }
    have r6 : Run tx s0 s6 :=
      Run.step r5 (Step.sync rfl)
    let s7 : State Oid := { s6 with
      lock := setLock s6 .headGuard none
      used := ⟨.unlink, .headGuard, s6.lock .headGuard⟩ :: s6.used }
    have hHeadStillOwned : owns tx s6 .headGuard := by
      simp [owns, s6, s5, s4, s3, s2, s1h, setLock]
    have r7 : Run tx s0 s7 :=
      Run.step r6 (Step.cleanup (Or.inr (Or.inl rfl)) hHeadStillOwned)
    refine ⟨effects, s7, hPlan, r7, rfl, rfl, rfl, ?_, ?_⟩
    · simp [s7, s6, s5, setLock]
    · simp [s7, setLock]

end Plan
end RgitSpec.WriteLifecycle
