import Std

namespace RgitSpec.Investigation

/-- Reachability is counted within the candidate range and includes the commit
itself. A skipped revision remains part of the range but cannot be selected. -/
structure Candidate where
  reachable : Nat
  skipped : Bool
  deriving DecidableEq

def score (total : Nat) (candidate : Candidate) : Nat :=
  min candidate.reachable (total - candidate.reachable)

def bestScore (total : Nat) (candidates : List Candidate) : Nat :=
  match candidates with
  | [] => 0
  | first :: rest =>
    if first.skipped then bestScore total rest
    else max (score total first) (bestScore total rest)

theorem bestScore_dominates (total : Nat) (candidates : List Candidate)
    (candidate : Candidate) (member : candidate ∈ candidates)
    (eligible : candidate.skipped = false) :
    score total candidate ≤ bestScore total candidates := by
  induction candidates with
  | nil => simp at member
  | cons first rest ih =>
    rcases List.mem_cons.mp member with equal | member
    · subst first
      simpa [bestScore, eligible] using Nat.le_max_left (score total candidate) (bestScore total rest)
    · by_cases skipped : first.skipped = true
      · simpa [bestScore, skipped] using ih member
      · simp only [bestScore, skipped, Bool.false_eq_true, ↓reduceIte]
        exact Nat.le_trans (ih member) (Nat.le_max_right _ _)

/-- Each journal entry compares actual bytes under that file's lock. Replaying
an entry accepts either the old state or the already published state. -/
def replayFile {α : Type} [DecidableEq α] (old next actual : α) : Option α :=
  if actual = old ∨ actual = next then some next else none

theorem replay_accepts_old_or_published {α : Type} [DecidableEq α] (old next : α) :
    replayFile old next old = some next ∧ replayFile old next next = some next := by
  simp [replayFile]

theorem replay_preserves_foreign_state {α : Type} [DecidableEq α]
    (old next actual : α) (differentOld : actual ≠ old)
    (differentNext : actual ≠ next) :
    replayFile old next actual = none := by
  simp [replayFile, differentOld, differentNext]

/-- Files expiry holds the ref lock across both renames. A fresh observer can
see the old ref with the retained log if the process stops between renames. -/
inductive ExpiryCut
  | beforeLog | afterLog | afterRef

def expiryObservation {α β : Type} (before after : α × β) :
    ExpiryCut → α × β
  | .beforeLog => before
  | .afterLog => (before.1, after.2)
  | .afterRef => after

theorem expired_ref_requires_retained_log {α β : Type} (before after : α × β)
    (cut : ExpiryCut) (changed : before.1 ≠ after.1)
    (observed : (expiryObservation before after cut).1 = after.1) :
    (expiryObservation before after cut).2 = after.2 := by
  cases cut with
  | beforeLog => exact False.elim (changed observed)
  | afterLog => rfl
  | afterRef => rfl

end RgitSpec.Investigation
