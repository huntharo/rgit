import Std

namespace RgitSpec.Merge

/-- A missing path is represented by none, just like a present file participates
in the equality comparisons against the base. -/
inductive Decision (α : Type) where
  | resolved (entry : Option α)
  | conflict (base ours theirs : Option α)
  deriving DecidableEq

def entry [DecidableEq α] (base ours theirs : Option α) : Decision α :=
  if ours = theirs then .resolved ours
  else if base = ours then .resolved theirs
  else if base = theirs then .resolved ours
  else .conflict base ours theirs

theorem entry_agreement [DecidableEq α] (base value : Option α) :
    entry base value value = .resolved value := by simp [entry]

theorem entry_ours_unchanged [DecidableEq α] (base theirs : Option α) :
    entry base base theirs = .resolved theirs := by
  by_cases h : base = theirs
  · subst theirs; simp [entry]
  · simp [entry, h]

theorem entry_theirs_unchanged [DecidableEq α] (base ours : Option α) :
    entry base ours base = .resolved ours := by
  by_cases h : ours = base
  · subst ours; simp [entry]
  · simp [entry, h, Ne.symm h]

theorem divergent_entries_preserve_inputs [DecidableEq α] (base ours theirs : Option α)
    (ho : ours ≠ base) (ht : theirs ≠ base) (hd : ours ≠ theirs) :
    entry base ours theirs = .conflict base ours theirs := by
  simp [entry, hd, Ne.symm ho, Ne.symm ht]

/-- Render two base-ordered regions whose edit spans do not overlap.
The unchanged gap, prefix and suffix may be empty. -/
def renderDisjoint (before left gap right after : List α) : List α :=
  (before ++ left) ++ (gap ++ (right ++ after))

theorem disjoint_preserves_gap (before left gap right after : List α) :
    ((renderDisjoint before left gap right after).drop (before.length + left.length)).take
      gap.length = gap := by
  rw [← List.length_append, renderDisjoint, List.drop_left, List.take_left]

/-- A text merge uses the NUL heuristic on a bounded prefix of each blob. -/
def binary (bytes : List UInt8) : Bool := (bytes.take 8000).contains 0

theorem zero_prefix_is_binary (bytes : List UInt8) :
    binary (0 :: bytes) = true := by simp [binary, List.take_succ_cons]

end RgitSpec.Merge
