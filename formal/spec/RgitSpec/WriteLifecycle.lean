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

end RgitSpec.WriteLifecycle
