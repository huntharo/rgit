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

/-- Unsupported writes refuse before emitting any effect. When a named ref
requires logging or HEAD-target matching (`pub.needsHeadLock = true`), the
emitted effect sequence brackets target locking, CAS, publication, and
directory sync between `[acquireHeadLock, readHeadTarget]` and trailing
`releaseHeadLock` with no duplicate HEAD-lock effects. Otherwise neither
HEAD-lock effect appears. -/
theorem plan_head_lock_contract (validRef : Bool) (objects : List (ObjectAction Oid))
    (pub : Publication Oid) :
    plan false validRef objects pub = none ∧
    ∀ effects, plan true true objects pub = some effects →
      (pub.needsHeadLock = true →
        ∃ name expected new log req pre mid,
          pub = .ref name expected new log req ∧
          effects = pre ++ [.acquireHeadLock, .readHeadTarget name req] ++ mid ++
            [.renameOwnedLock (.ref name), .syncTargetDirectory (.ref name), .releaseHeadLock] ∧
          Effect.acquireTargetLock (.ref name) ∈ mid ∧
          Effect.compareUnderLock (.ref name) expected ∈ mid ∧
          Effect.acquireHeadLock ∉ pre ∧ Effect.releaseHeadLock ∉ pre ∧
          Effect.acquireHeadLock ∉ mid ∧ Effect.releaseHeadLock ∉ mid) ∧
      (pub.needsHeadLock = false →
        Effect.acquireHeadLock ∉ effects ∧ Effect.releaseHeadLock ∉ effects) := by
  refine ⟨rfl, fun effects hPlan => ?_⟩
  have hObj := not_mem_objectEffects_head objects
  cases pub with
  | index expected =>
    simp only [plan, Publication.target, Publication.expected, Publication.newOid,
      Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
      ite_false, Option.some.injEq] at hPlan
    subst hPlan
    refine ⟨fun h => Bool.noConfusion h, fun _ => ?_⟩
    simp [hObj.1, hObj.2]
  | detachedHead expected new log =>
    cases log <;> (
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        ite_false, Option.some.injEq] at hPlan
      subst hPlan
      refine ⟨fun h => Bool.noConfusion h, fun _ => ?_⟩
      simp [hObj.1, hObj.2])
  | ref name expected new log req =>
    cases log <;> cases req
    · simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_self, ite_false, Option.some.injEq] at hPlan
      subst hPlan
      refine ⟨fun h => Bool.noConfusion h, fun _ => ?_⟩
      simp [hObj.1, hObj.2]
    · simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_true, ite_false, ite_true, Option.some.injEq] at hPlan
      subst hPlan
      refine ⟨fun _ => ?_, fun h => Bool.noConfusion h⟩
      refine ⟨name, expected, new, false, true,
        [.preflight] ++ (objectEffects objects ++ [.requireDurableObject new]),
        [.acquireTargetLock (.ref name), .compareUnderLock (.ref name) expected,
         .writeAndSyncLock (.ref name) (some new), .confirmLockOwnership (.ref name)],
        rfl, ?_, by simp, by simp, by simp [hObj.1], by simp [hObj.2], by simp, by simp⟩
      simp [List.append_assoc]
    · simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.true_or, ite_false, ite_true, Option.some.injEq] at hPlan
      subst hPlan
      refine ⟨fun _ => ?_, fun h => Bool.noConfusion h⟩
      refine ⟨name, expected, new, true, false,
        [.preflight] ++ (objectEffects objects ++ [.requireDurableObject new]),
        [.acquireTargetLock (.ref name), .compareUnderLock (.ref name) expected,
         .writeAndSyncLock (.ref name) (some new), .confirmLockOwnership (.ref name),
         .appendAndSyncReflog (.ref name) expected new,
         .appendAndSyncHeadReflogIfMatched expected new],
        rfl, ?_, by simp, by simp, by simp [hObj.1], by simp [hObj.2], by simp, by simp⟩
      simp [List.append_assoc]
    · simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_true, ite_false, ite_true, Option.some.injEq] at hPlan
      subst hPlan
      refine ⟨fun _ => ?_, fun h => Bool.noConfusion h⟩
      refine ⟨name, expected, new, true, true,
        [.preflight] ++ (objectEffects objects ++ [.requireDurableObject new]),
        [.acquireTargetLock (.ref name), .compareUnderLock (.ref name) expected,
         .writeAndSyncLock (.ref name) (some new), .confirmLockOwnership (.ref name),
         .appendAndSyncReflog (.ref name) expected new,
         .appendAndSyncHeadReflogIfMatched expected new],
        rfl, ?_, by simp, by simp, by simp [hObj.1], by simp [hObj.2], by simp, by simp⟩
      simp [List.append_assoc]

/-- Operational semantics relating each emitted planner `Effect` directly to
its `WriteLifecycle.Step` transitions. Every step enforces phase ordering:
preflight and object durability run strictly while `.idle`, locks acquire in
`HEAD`-then-target order, CAS precedes write/reflog/publish, and HEAD cleanup
follows directory sync. -/
inductive ExecEffect (tx : Transaction Oid) (durableNew : Oid → Prop) :
    State Oid → Effect Oid → State Oid → Prop where
  | preflight {s : State Oid} :
    s.phase = .idle →
    ExecEffect tx durableNew s .preflight s
  | installObject {s : State Oid} {oid : Oid} :
    s.phase = .idle →
    ExecEffect tx durableNew s (.installObject oid) s
  | requireDurableObject {s : State Oid} {oid : Oid} :
    s.phase = .idle →
    ExecEffect tx durableNew s (.requireDurableObject oid) s
  | acquireHeadLock {s mid next : State Oid} :
    Step tx s mid →
    mid.phase = .objectsWritten →
    mid.durable = durableNew →
    Step tx mid next →
    tx.needsHead = true →
    next = { mid with lock := setLock mid .headGuard (some (tx.token .headGuard)) } →
    ExecEffect tx durableNew s .acquireHeadLock next
  | readHeadTarget {s : State Oid} {name : List UInt8} {req : Bool} :
    s.phase = .objectsWritten →
    owns tx s .headGuard →
    ExecEffect tx durableNew s (.readHeadTarget name req) s
  | acquireTargetDirect {s mid next : State Oid} {target : Target} :
    tx.needsHead = false →
    Step tx s mid →
    mid.phase = .objectsWritten →
    mid.durable = durableNew →
    Step tx mid next →
    next = { mid with phase := .locksHeld, lock := setLock mid .target (some (tx.token .target)) } →
    ExecEffect tx durableNew s (.acquireTargetLock target) next
  | acquireTargetAfterHead {s next : State Oid} {target : Target} :
    tx.needsHead = true →
    owns tx s .headGuard →
    Step tx s next →
    next = { s with phase := .locksHeld, lock := setLock s .target (some (tx.token .target)) } →
    ExecEffect tx durableNew s (.acquireTargetLock target) next
  | compareUnderLock {s next : State Oid} {target : Target} {expected : Option Oid} :
    Step tx s next →
    s.phase = .locksHeld →
    next = { s with phase := .casVerified } →
    ExecEffect tx durableNew s (.compareUnderLock target expected) next
  | writeAndSyncLock {s : State Oid} {target : Target} {new : Option Oid} :
    s.phase = .casVerified →
    readyLocks tx s →
    ExecEffect tx durableNew s (.writeAndSyncLock target new) s
  | confirmLockNoLog {s next : State Oid} {target : Target} :
    tx.logRef = false →
    Step tx s next →
    s.phase = .casVerified →
    next = { s with phase := .reflogAppended, logged := false } →
    ExecEffect tx durableNew s (.confirmLockOwnership target) next
  | confirmLockWithLog {s : State Oid} {target : Target} :
    tx.logRef = true →
    s.phase = .casVerified →
    readyLocks tx s →
    ExecEffect tx durableNew s (.confirmLockOwnership target) s
  | appendAndSyncReflog {s next : State Oid} {target : Target} {old : Option Oid} {new : Oid} :
    tx.logRef = true →
    Step tx s next →
    s.phase = .casVerified →
    next = { s with phase := .reflogAppended, logged := true } →
    ExecEffect tx durableNew s (.appendAndSyncReflog target old new) next
  | appendAndSyncHeadReflog {s : State Oid} {old : Option Oid} {new : Oid} :
    tx.logRef = true →
    tx.needsHead = true →
    s.phase = .reflogAppended →
    readyLocks tx s →
    ExecEffect tx durableNew s (.appendAndSyncHeadReflogIfMatched old new) s
  | renameOwnedLock {s next : State Oid} {target : Target} :
    Step tx s next →
    s.phase = .reflogAppended →
    next = { s with
      phase := .published
      visible := tx.new
      lock := setLock s .target none
      used := ⟨.publish, .target, s.lock .target⟩ :: s.used } →
    ExecEffect tx durableNew s (.renameOwnedLock target) next
  | syncTargetDirectory {s next : State Oid} {target : Target} :
    Step tx s next →
    s.phase = .published →
    next = { s with phase := .synced } →
    ExecEffect tx durableNew s (.syncTargetDirectory target) next
  | releaseHeadLock {s next : State Oid} :
    tx.needsHead = true →
    Step tx s next →
    s.phase = .synced →
    owns tx s .headGuard →
    next = { s with
      lock := setLock s .headGuard none
      used := ⟨.unlink, .headGuard, s.lock .headGuard⟩ :: s.used } →
    ExecEffect tx durableNew s .releaseHeadLock next

/-- Sequential execution of an emitted planner effect list. -/
inductive Exec (tx : Transaction Oid) (durableNew : Oid → Prop) :
    List (Effect Oid) → State Oid → State Oid → Prop where
  | nil {s : State Oid} : Exec tx durableNew [] s s
  | cons {e : Effect Oid} {rest : List (Effect Oid)} {s mid final : State Oid} :
    ExecEffect tx durableNew s e mid →
    Exec tx durableNew rest mid final →
    Exec tx durableNew (e :: rest) s final

private theorem exec_append {tx : Transaction Oid} {durableNew : Oid → Prop}
    {xs ys : List (Effect Oid)} {s mid final : State Oid}
    (h1 : Exec tx durableNew xs s mid) (h2 : Exec tx durableNew ys mid final) :
    Exec tx durableNew (xs ++ ys) s final := by
  induction h1 with
  | nil => exact h2
  | cons step _ ih => exact Exec.cons step (ih h2)

private theorem exec_objectEffects {tx : Transaction Oid} {durableNew : Oid → Prop}
    (objects : List (ObjectAction Oid)) {s : State Oid} (hIdle : s.phase = .idle) :
    Exec tx durableNew (objectEffects objects) s s := by
  induction objects with
  | nil => exact Exec.nil
  | cons a rest ih =>
    cases a with
    | install oid =>
      exact Exec.cons (ExecEffect.installObject hIdle)
        (Exec.cons (ExecEffect.requireDurableObject hIdle) ih)
    | require oid =>
      exact Exec.cons (ExecEffect.requireDurableObject hIdle) ih

private theorem run_trans {tx : Transaction Oid} {s mid final : State Oid}
    (h1 : Run tx s mid) (h2 : Run tx mid final) : Run tx s final := by
  induction h2 with
  | start => exact h1
  | step _ st ih => exact Run.step ih st

/-- Every single-effect execution induces a valid `WriteLifecycle.Run`. -/
theorem execEffect_implies_run {tx : Transaction Oid} {durableNew : Oid → Prop}
    {s next : State Oid} {e : Effect Oid}
    (h : ExecEffect tx durableNew s e next) : Run tx s next := by
  cases h with
  | preflight _ | installObject _ | requireDurableObject _
  | readHeadTarget _ _ | writeAndSyncLock _ _ | confirmLockWithLog _ _ _
  | appendAndSyncHeadReflog _ _ _ _ =>
    exact Run.start
  | acquireHeadLock st1 _ _ st2 _ _ | acquireTargetDirect _ st1 _ _ st2 _ =>
    exact Run.step (Run.step Run.start st1) st2
  | acquireTargetAfterHead _ _ st _ | compareUnderLock st _ _
  | confirmLockNoLog _ st _ _ | appendAndSyncReflog _ st _ _
  | renameOwnedLock st _ _ | syncTargetDirectory st _ _ | releaseHeadLock _ st _ _ _ =>
    exact Run.step Run.start st

/-- Executing any effect list under `Exec` produces a valid `WriteLifecycle.Run`. -/
theorem exec_implies_run {tx : Transaction Oid} {durableNew : Oid → Prop}
    {effects : List (Effect Oid)} {s final : State Oid}
    (h : Exec tx durableNew effects s final) : Run tx s final := by
  induction h with
  | nil => exact Run.start
  | cons step _ ih => exact run_trans (execEffect_implies_run step) ih

/-- Every effect list emitted by `Plan.plan` executes step-by-step under `Exec`
from `initial tx durable locks` to a `.synced` final state, inducing a valid
`WriteLifecycle.Run` with `visible = tx.new`, `logged = tx.logRef`, and every
acquired lock published or released. -/
theorem plan_refines_lifecycle {Oid : Type}
    (tx : Transaction Oid) (durable durableNew : Oid → Prop)
    (locks : Slot → Option Nat) (objects : List (ObjectAction Oid))
    (pub : Publication Oid) (effects : List (Effect Oid))
    (hPlan : plan true true objects pub = some effects)
    (hHead : tx.needsHead = pub.needsHeadLock)
    (hLog : tx.logRef = pub.log)
    (hExpected : tx.old.bytes = tx.expected)
    (hVacantTarget : locks .target = none)
    (hVacantHead : locks .headGuard = none)
    (hGrows : ∀ oid, durable oid → durableNew oid)
    (hNewDurable : Object.ObjectsBeforeNames tx.edge durableNew tx.new.roots) :
    ∃ final,
      Exec tx durableNew effects (initial tx durable locks) final ∧
      Run tx (initial tx durable locks) final ∧
      final.phase = .synced ∧
      final.visible = tx.new ∧
      final.logged = tx.logRef ∧
      final.lock .target = none ∧
      final.lock .headGuard = none := by
  let s0 := initial tx durable locks
  have hIdle0 : s0.phase = .idle := rfl
  let s1 : State Oid := { s0 with phase := .objectsWritten, durable := durableNew }
  have stWrite : Step tx s0 s1 := Step.writeObjects rfl hGrows hNewDurable
  -- Shared suffix executor once locks are held in `s2` with `readyLocks tx s2`.
  have execPostLock :
      ∀ (target : Target) (expected new : Option Oid) (s2 : State Oid)
        (hPhase2 : s2.phase = .locksHeld) (hVis2 : s2.visible = tx.old)
        (hLocks2 : readyLocks tx s2)
        (hHeadAfterTarget : tx.needsHead = false → s2.lock .headGuard = none),
        let reflog := match tx.logRef, new with
          | true, some oid =>
            Effect.appendAndSyncReflog target expected oid ::
              (if tx.needsHead then [Effect.appendAndSyncHeadReflogIfMatched expected oid] else [])
          | _, _ => []
        let headRelease := if tx.needsHead then [Effect.releaseHeadLock] else []
        (tx.logRef = true → new.isSome = true) →
        ∃ final,
          Exec tx durableNew
            ([Effect.compareUnderLock target expected,
              Effect.writeAndSyncLock target new,
              Effect.confirmLockOwnership target] ++
             reflog ++
             [Effect.renameOwnedLock target,
              Effect.syncTargetDirectory target] ++
             headRelease)
            s2 final ∧
          final.phase = .synced ∧
          final.visible = tx.new ∧
          final.logged = tx.logRef ∧
          final.lock .target = none ∧
          final.lock .headGuard = none := by
    intro target expected new s2 hPhase2 hVis2 hLocks2 hHeadAfterTarget reflog headRelease hNewSome
    let s3 : State Oid := { s2 with phase := .casVerified }
    have stCas : Step tx s2 s3 := Step.compareAndSwap hPhase2 hLocks2 (hVis2 ▸ hExpected)
    have hLocks3 : readyLocks tx s3 := hLocks2
    let s4 : State Oid := { s3 with phase := .reflogAppended, logged := tx.logRef }
    have stReflog : Step tx s3 s4 := Step.appendReflog rfl hLocks3
    have hLocks4 : readyLocks tx s4 := hLocks3
    let s5 : State Oid := { s4 with
      phase := .published
      visible := tx.new
      lock := setLock s4 .target none
      used := ⟨.publish, .target, s4.lock .target⟩ :: s4.used }
    have stPub : Step tx s4 s5 := Step.publish rfl hLocks4
    let s6 : State Oid := { s5 with phase := .synced }
    have stSync : Step tx s5 s6 := Step.sync rfl
    have exConfirmReflog :
        Exec tx durableNew ([Effect.confirmLockOwnership target] ++ reflog) s3 s4 := by
      cases hL : tx.logRef with
      | false =>
        have hRefEmpty : reflog = [] := by simp [reflog, hL]
        rw [hRefEmpty, List.append_nil]
        have stR : Step tx s3 { s3 with phase := .reflogAppended, logged := false } := by
          simpa [s4, hL] using stReflog
        have hEq4 : s4 = { s3 with phase := .reflogAppended, logged := false } := by
          simp [s4, hL]
        rw [hEq4]
        exact Exec.cons (ExecEffect.confirmLockNoLog hL stR rfl rfl) Exec.nil
      | true =>
        cases new with
        | none =>
          have hSome := hNewSome hL
          simp at hSome
        | some oid =>
          have stR : Step tx s3 { s3 with phase := .reflogAppended, logged := true } := by
            simpa [s4, hL] using stReflog
          have hEq4 : s4 = { s3 with phase := .reflogAppended, logged := true } := by
            simp [s4, hL]
          cases hH : tx.needsHead with
          | false =>
            have hRef : reflog = [Effect.appendAndSyncReflog target expected oid] := by
              simp [reflog, hL, hH]
            rw [hRef, hEq4]
            exact Exec.cons (ExecEffect.confirmLockWithLog hL rfl hLocks3)
              (Exec.cons (ExecEffect.appendAndSyncReflog hL stR rfl rfl) Exec.nil)
          | true =>
            have hRef : reflog = [Effect.appendAndSyncReflog target expected oid,
                Effect.appendAndSyncHeadReflogIfMatched expected oid] := by
              simp [reflog, hL, hH]
            rw [hRef]
            exact Exec.cons (ExecEffect.confirmLockWithLog hL rfl hLocks3)
              (Exec.cons (ExecEffect.appendAndSyncReflog hL stReflog rfl (by simp [s4, hL]))
                (Exec.cons (ExecEffect.appendAndSyncHeadReflog hL hH rfl hLocks4) Exec.nil))
    have exCasToReflog :
        Exec tx durableNew
          ([Effect.compareUnderLock target expected,
            Effect.writeAndSyncLock target new,
            Effect.confirmLockOwnership target] ++ reflog) s2 s4 :=
      Exec.cons (ExecEffect.compareUnderLock stCas hPhase2 rfl)
        (Exec.cons (ExecEffect.writeAndSyncLock rfl hLocks3) exConfirmReflog)
    cases hH : tx.needsHead with
    | false =>
      have hRel : headRelease = [] := by simp [headRelease, hH]
      rw [hRel, List.append_nil]
      have exPubSync :
          Exec tx durableNew
            [Effect.renameOwnedLock target, Effect.syncTargetDirectory target] s4 s6 :=
        Exec.cons (ExecEffect.renameOwnedLock stPub rfl rfl)
          (Exec.cons (ExecEffect.syncTargetDirectory stSync rfl rfl) Exec.nil)
      refine ⟨s6, ?_, rfl, rfl, rfl, by simp [s6, s5, setLock], ?_⟩
      · simpa [List.append_assoc] using exec_append exCasToReflog exPubSync
      · simp [s6, s5, s4, s3, setLock, hHeadAfterTarget hH]
    | true =>
      have hRel : headRelease = [Effect.releaseHeadLock] := by simp [headRelease, hH]
      rw [hRel]
      have hHeadOwn6 : owns tx s6 .headGuard := by
        have hHeadOwn2 : owns tx s2 .headGuard := hLocks2.2 hH
        simpa [owns, s6, s5, s4, s3, setLock] using hHeadOwn2
      let s7 : State Oid := { s6 with
        lock := setLock s6 .headGuard none
        used := ⟨.unlink, .headGuard, s6.lock .headGuard⟩ :: s6.used }
      have stRel : Step tx s6 s7 := Step.cleanup (Or.inr (Or.inl rfl)) hHeadOwn6
      have exPubSyncRel :
          Exec tx durableNew
            ([Effect.renameOwnedLock target, Effect.syncTargetDirectory target] ++
             [Effect.releaseHeadLock]) s4 s7 :=
        Exec.cons (ExecEffect.renameOwnedLock stPub rfl rfl)
          (Exec.cons (ExecEffect.syncTargetDirectory stSync rfl rfl)
            (Exec.cons (ExecEffect.releaseHeadLock hH stRel rfl hHeadOwn6 rfl) Exec.nil))
      refine ⟨s7, ?_, rfl, rfl, rfl, by simp [s7, s6, s5, setLock], by simp [s7, setLock]⟩
      · simpa [List.append_assoc] using exec_append exCasToReflog exPubSyncRel
  -- Dispatch on the concrete `pub` and execute the exact `effects` list returned by `plan`.
  cases pub with
  | index expected =>
    have hHeadF : tx.needsHead = false := by simpa [Publication.needsHeadLock] using hHead
    have hLogF : tx.logRef = false := by simpa [Publication.log] using hLog
    simp only [plan, Publication.target, Publication.expected, Publication.newOid,
      Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
      ite_false, List.append_nil, Option.some.injEq] at hPlan
    subst hPlan
    let s2 : State Oid := { s1 with phase := .locksHeld, lock := setLock s1 .target (some (tx.token .target)) }
    have stAcq : Step tx s1 s2 :=
      Step.acquireTarget rfl hVacantTarget (fun h => by rw [hHeadF] at h; exact Bool.noConfusion h)
    have hLocks2 : readyLocks tx s2 :=
      ⟨by simp [owns, s2, setLock], fun h => by rw [hHeadF] at h; exact Bool.noConfusion h⟩
    have exPrefix :
        Exec tx durableNew
          ([Effect.preflight] ++ objectEffects objects ++ [Effect.acquireTargetLock .index]) s0 s2 :=
      exec_append
        (Exec.cons (ExecEffect.preflight hIdle0) (exec_objectEffects objects hIdle0))
        (Exec.cons (ExecEffect.acquireTargetDirect hHeadF stWrite rfl rfl stAcq rfl) Exec.nil)
    have ⟨final, exSuffix, hFinal⟩ :=
      execPostLock .index expected none s2 rfl rfl hLocks2
        (fun _ => by simp [s2, s1, s0, initial, setLock, hVacantHead])
        (fun h => by rw [hLogF] at h; exact Bool.noConfusion h)
    have exAll := exec_append exPrefix exSuffix
    have exGoal : Exec tx durableNew
        ([Effect.preflight] ++ objectEffects objects ++
          [Effect.acquireTargetLock .index,
           Effect.compareUnderLock .index expected,
           Effect.writeAndSyncLock .index none,
           Effect.confirmLockOwnership .index] ++
          [Effect.renameOwnedLock .index, Effect.syncTargetDirectory .index]) s0 final := by
      simpa [hHeadF, hLogF, List.append_assoc] using exAll
    exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩
  | detachedHead expected new log =>
    have hHeadF : tx.needsHead = false := by simpa [Publication.needsHeadLock] using hHead
    have hLogEq : tx.logRef = log := by simpa [Publication.log] using hLog
    simp only [plan, Publication.target, Publication.expected, Publication.newOid,
      Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
      ite_false, List.append_nil, Option.some.injEq] at hPlan
    subst hPlan
    let s2 : State Oid := { s1 with phase := .locksHeld, lock := setLock s1 .target (some (tx.token .target)) }
    have stAcq : Step tx s1 s2 :=
      Step.acquireTarget rfl hVacantTarget (fun h => by rw [hHeadF] at h; exact Bool.noConfusion h)
    have hLocks2 : readyLocks tx s2 :=
      ⟨by simp [owns, s2, setLock], fun h => by rw [hHeadF] at h; exact Bool.noConfusion h⟩
    have exObjs : Exec tx durableNew (objectEffects objects ++ [Effect.requireDurableObject new]) s0 s0 :=
      exec_append (exec_objectEffects objects hIdle0)
        (Exec.cons (ExecEffect.requireDurableObject hIdle0) Exec.nil)
    have exPrefix :
        Exec tx durableNew
          (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
            [Effect.acquireTargetLock .detachedHead]) s0 s2 :=
      exec_append (Exec.cons (ExecEffect.preflight hIdle0) exObjs)
        (Exec.cons (ExecEffect.acquireTargetDirect hHeadF stWrite rfl rfl stAcq rfl) Exec.nil)
    have ⟨final, exSuffix, hFinal⟩ :=
      execPostLock .detachedHead expected (some new) s2 rfl rfl hLocks2
        (fun _ => by simp [s2, s1, s0, initial, setLock, hVacantHead])
        (fun _ => rfl)
    have exCombined := exec_append exPrefix exSuffix
    have exGoal : Exec tx durableNew
        (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
          [Effect.acquireTargetLock .detachedHead,
           Effect.compareUnderLock .detachedHead expected,
           Effect.writeAndSyncLock .detachedHead (some new),
           Effect.confirmLockOwnership .detachedHead] ++
          (match log, some new with
            | true, some oid => [Effect.appendAndSyncReflog .detachedHead expected oid]
            | _, _ => []) ++
          [Effect.renameOwnedLock .detachedHead, Effect.syncTargetDirectory .detachedHead]) s0 final := by
      cases log <;> simpa [hHeadF, hLogEq, List.append_assoc] using exCombined
    exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩
  | ref name expected new log req =>
    have exObjs : Exec tx durableNew (objectEffects objects ++ [Effect.requireDurableObject new]) s0 s0 :=
      exec_append (exec_objectEffects objects hIdle0)
        (Exec.cons (ExecEffect.requireDurableObject hIdle0) Exec.nil)
    cases log <;> cases req
    · have hHeadF : tx.needsHead = false := by simpa [Publication.needsHeadLock] using hHead
      have hLogF : tx.logRef = false := by simpa [Publication.log] using hLog
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_self, ite_false, List.append_nil, Option.some.injEq] at hPlan
      subst hPlan
      let s2 : State Oid := { s1 with phase := .locksHeld, lock := setLock s1 .target (some (tx.token .target)) }
      have stAcq : Step tx s1 s2 :=
        Step.acquireTarget rfl hVacantTarget (fun h => by rw [hHeadF] at h; exact Bool.noConfusion h)
      have hLocks2 : readyLocks tx s2 :=
        ⟨by simp [owns, s2, setLock], fun h => by rw [hHeadF] at h; exact Bool.noConfusion h⟩
      have exPrefix :
          Exec tx durableNew
            (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
              [Effect.acquireTargetLock (.ref name)]) s0 s2 :=
        exec_append (Exec.cons (ExecEffect.preflight hIdle0) exObjs)
          (Exec.cons (ExecEffect.acquireTargetDirect hHeadF stWrite rfl rfl stAcq rfl) Exec.nil)
      have ⟨final, exSuffix, hFinal⟩ :=
        execPostLock (.ref name) expected (some new) s2 rfl rfl hLocks2
          (fun _ => by simp [s2, s1, s0, initial, setLock, hVacantHead])
          (fun _ => rfl)
      have exCombined := exec_append exPrefix exSuffix
      have exGoal : Exec tx durableNew
          (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
            [Effect.acquireTargetLock (.ref name),
             Effect.compareUnderLock (.ref name) expected,
             Effect.writeAndSyncLock (.ref name) (some new),
             Effect.confirmLockOwnership (.ref name)] ++
            [Effect.renameOwnedLock (.ref name), Effect.syncTargetDirectory (.ref name)]) s0 final := by
        simpa [hHeadF, hLogF, List.append_assoc] using exCombined
      exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩
    · have hHeadT : tx.needsHead = true := by simpa [Publication.needsHeadLock] using hHead
      have hLogF : tx.logRef = false := by simpa [Publication.log] using hLog
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_true, ite_false, ite_true, List.append_nil, Option.some.injEq] at hPlan
      subst hPlan
      let s1h : State Oid := { s1 with lock := setLock s1 .headGuard (some (tx.token .headGuard)) }
      have stHead : Step tx s1 s1h := Step.acquireHead rfl hHeadT hVacantHead
      have hHeadOwn1h : owns tx s1h .headGuard := by simp [owns, s1h, setLock]
      let s2 : State Oid := { s1h with phase := .locksHeld, lock := setLock s1h .target (some (tx.token .target)) }
      have hTargetVac1h : s1h.lock .target = none := by
        simp [s1h, s1, s0, initial, setLock, hVacantTarget]
      have stAcq : Step tx s1h s2 :=
        Step.acquireTarget rfl hTargetVac1h (fun _ => hHeadOwn1h)
      have hLocks2 : readyLocks tx s2 :=
        ⟨by simp [owns, s2, setLock], fun _ => by simp [owns, s2, s1h, setLock]⟩
      have exPrefix :
          Exec tx durableNew
            (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
              [Effect.acquireHeadLock, Effect.readHeadTarget name true,
               Effect.acquireTargetLock (.ref name)]) s0 s2 :=
        exec_append (Exec.cons (ExecEffect.preflight hIdle0) exObjs)
          (Exec.cons (ExecEffect.acquireHeadLock stWrite rfl rfl stHead hHeadT rfl)
            (Exec.cons (ExecEffect.readHeadTarget rfl hHeadOwn1h)
              (Exec.cons (ExecEffect.acquireTargetAfterHead hHeadT hHeadOwn1h stAcq rfl) Exec.nil)))
      have ⟨final, exSuffix, hFinal⟩ :=
        execPostLock (.ref name) expected (some new) s2 rfl rfl hLocks2
          (fun h => by rw [hHeadT] at h; exact Bool.noConfusion h)
          (fun _ => rfl)
      have exCombined := exec_append exPrefix exSuffix
      have exGoal : Exec tx durableNew
          (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
            [Effect.acquireHeadLock, Effect.readHeadTarget name true] ++
            [Effect.acquireTargetLock (.ref name),
             Effect.compareUnderLock (.ref name) expected,
             Effect.writeAndSyncLock (.ref name) (some new),
             Effect.confirmLockOwnership (.ref name)] ++
            [Effect.renameOwnedLock (.ref name), Effect.syncTargetDirectory (.ref name)] ++
            [Effect.releaseHeadLock]) s0 final := by
        simpa [hHeadT, hLogF, List.append_assoc] using exCombined
      exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩
    · have hHeadT : tx.needsHead = true := by simpa [Publication.needsHeadLock] using hHead
      have hLogT : tx.logRef = true := by simpa [Publication.log] using hLog
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.true_or, ite_false, ite_true, Option.some.injEq] at hPlan
      subst hPlan
      let s1h : State Oid := { s1 with lock := setLock s1 .headGuard (some (tx.token .headGuard)) }
      have stHead : Step tx s1 s1h := Step.acquireHead rfl hHeadT hVacantHead
      have hHeadOwn1h : owns tx s1h .headGuard := by simp [owns, s1h, setLock]
      let s2 : State Oid := { s1h with phase := .locksHeld, lock := setLock s1h .target (some (tx.token .target)) }
      have hTargetVac1h : s1h.lock .target = none := by
        simp [s1h, s1, s0, initial, setLock, hVacantTarget]
      have stAcq : Step tx s1h s2 :=
        Step.acquireTarget rfl hTargetVac1h (fun _ => hHeadOwn1h)
      have hLocks2 : readyLocks tx s2 :=
        ⟨by simp [owns, s2, setLock], fun _ => by simp [owns, s2, s1h, setLock]⟩
      have exPrefix :
          Exec tx durableNew
            (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
              [Effect.acquireHeadLock, Effect.readHeadTarget name false,
               Effect.acquireTargetLock (.ref name)]) s0 s2 :=
        exec_append (Exec.cons (ExecEffect.preflight hIdle0) exObjs)
          (Exec.cons (ExecEffect.acquireHeadLock stWrite rfl rfl stHead hHeadT rfl)
            (Exec.cons (ExecEffect.readHeadTarget rfl hHeadOwn1h)
              (Exec.cons (ExecEffect.acquireTargetAfterHead hHeadT hHeadOwn1h stAcq rfl) Exec.nil)))
      have ⟨final, exSuffix, hFinal⟩ :=
        execPostLock (.ref name) expected (some new) s2 rfl rfl hLocks2
          (fun h => by rw [hHeadT] at h; exact Bool.noConfusion h)
          (fun _ => rfl)
      have exCombined := exec_append exPrefix exSuffix
      have exGoal : Exec tx durableNew
          (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
            [Effect.acquireHeadLock, Effect.readHeadTarget name false] ++
            [Effect.acquireTargetLock (.ref name),
             Effect.compareUnderLock (.ref name) expected,
             Effect.writeAndSyncLock (.ref name) (some new),
             Effect.confirmLockOwnership (.ref name)] ++
            [Effect.appendAndSyncReflog (.ref name) expected new,
             Effect.appendAndSyncHeadReflogIfMatched expected new] ++
            [Effect.renameOwnedLock (.ref name), Effect.syncTargetDirectory (.ref name)] ++
            [Effect.releaseHeadLock]) s0 final := by
        simpa [hHeadT, hLogT, List.append_assoc] using exCombined
      exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩
    · have hHeadT : tx.needsHead = true := by simpa [Publication.needsHeadLock] using hHead
      have hLogT : tx.logRef = true := by simpa [Publication.log] using hLog
      simp only [plan, Publication.target, Publication.expected, Publication.newOid,
        Publication.log, Publication.needsHeadLock, Bool.not_true, Bool.false_eq_true,
        Bool.or_true, ite_false, ite_true, Option.some.injEq] at hPlan
      subst hPlan
      let s1h : State Oid := { s1 with lock := setLock s1 .headGuard (some (tx.token .headGuard)) }
      have stHead : Step tx s1 s1h := Step.acquireHead rfl hHeadT hVacantHead
      have hHeadOwn1h : owns tx s1h .headGuard := by simp [owns, s1h, setLock]
      let s2 : State Oid := { s1h with phase := .locksHeld, lock := setLock s1h .target (some (tx.token .target)) }
      have hTargetVac1h : s1h.lock .target = none := by
        simp [s1h, s1, s0, initial, setLock, hVacantTarget]
      have stAcq : Step tx s1h s2 :=
        Step.acquireTarget rfl hTargetVac1h (fun _ => hHeadOwn1h)
      have hLocks2 : readyLocks tx s2 :=
        ⟨by simp [owns, s2, setLock], fun _ => by simp [owns, s2, s1h, setLock]⟩
      have exPrefix :
          Exec tx durableNew
            (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
              [Effect.acquireHeadLock, Effect.readHeadTarget name true,
               Effect.acquireTargetLock (.ref name)]) s0 s2 :=
        exec_append (Exec.cons (ExecEffect.preflight hIdle0) exObjs)
          (Exec.cons (ExecEffect.acquireHeadLock stWrite rfl rfl stHead hHeadT rfl)
            (Exec.cons (ExecEffect.readHeadTarget rfl hHeadOwn1h)
              (Exec.cons (ExecEffect.acquireTargetAfterHead hHeadT hHeadOwn1h stAcq rfl) Exec.nil)))
      have ⟨final, exSuffix, hFinal⟩ :=
        execPostLock (.ref name) expected (some new) s2 rfl rfl hLocks2
          (fun h => by rw [hHeadT] at h; exact Bool.noConfusion h)
          (fun _ => rfl)
      have exCombined := exec_append exPrefix exSuffix
      have exGoal : Exec tx durableNew
          (([Effect.preflight] ++ (objectEffects objects ++ [Effect.requireDurableObject new])) ++
            [Effect.acquireHeadLock, Effect.readHeadTarget name true] ++
            [Effect.acquireTargetLock (.ref name),
             Effect.compareUnderLock (.ref name) expected,
             Effect.writeAndSyncLock (.ref name) (some new),
             Effect.confirmLockOwnership (.ref name)] ++
            [Effect.appendAndSyncReflog (.ref name) expected new,
             Effect.appendAndSyncHeadReflogIfMatched expected new] ++
            [Effect.renameOwnedLock (.ref name), Effect.syncTargetDirectory (.ref name)] ++
            [Effect.releaseHeadLock]) s0 final := by
        simpa [hHeadT, hLogT, List.append_assoc] using exCombined
      exact ⟨final, exGoal, exec_implies_run exGoal, hFinal⟩

end Plan
end RgitSpec.WriteLifecycle
