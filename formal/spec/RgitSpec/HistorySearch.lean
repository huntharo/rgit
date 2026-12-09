namespace RgitSpec.HistorySearch

def select (predicate : Nat → Bool) (rows : List Nat) (skip limit : Nat) : List Nat :=
  ((rows.filter predicate).drop skip).take limit

theorem rejected_prefix_preserves_page (predicate : Nat → Bool) (rows : List Nat)
    (head skip limit : Nat) (rejected : predicate head = false) :
    select predicate (head :: rows) skip limit = select predicate rows skip limit := by
  simp [select, rejected]

def pickaxe (before after : Nat) : Bool :=
  before != after

theorem unchanged_count_is_rejected (count : Nat) :
    pickaxe count count = false := by
  simp [pickaxe]

inductive Recovery where
  | publish
  | advance
  | refuse
  deriving DecidableEq

/-- The journal already records the intended replacement. Publishing requires
the old reference to match under the publication lock. Observing the new
reference proves that the recorded action can advance. -/
def resumeFold (preimage replacement actual : Nat) : Recovery :=
  if actual = replacement then .advance
  else if actual = preimage then .publish
  else .refuse

theorem published_fold_advances_without_republication (old new : Nat) :
    resumeFold old new new = .advance := by
  simp [resumeFold]

theorem foreign_ref_cannot_resume_fold (old new actual : Nat)
    (hOld : actual ≠ old) (hNew : actual ≠ new) :
    resumeFold old new actual = .refuse := by
  simp [resumeFold, hOld, hNew]

end RgitSpec.HistorySearch
