namespace RgitSpec.Daily

/-- Stash drop publication is separate from worktree and index effects.
The snapshot represents the observed ref and reflog together. -/
structure PopState where
  saved : List Nat
  observed : List Nat
  applied : Bool

inductive ApplyResult where
  | cleanAndSynced
  | conflictingOrInterrupted

def recordApply (state : PopState) (result : ApplyResult) : PopState :=
  match result with
  | .cleanAndSynced => { state with applied := true }
  | .conflictingOrInterrupted => { state with applied := false }

/-- The caller may remove the selected entry after checking the observed
snapshot under its locks. Other worktree or index effects are abstracted. -/
def publishDrop (state : PopState) (position : Nat) : PopState :=
  if state.applied = true ∧ state.saved = state.observed then
    { state with saved := state.saved.eraseIdx position }
  else state

theorem failed_apply_preserves_saved (state : PopState) (position : Nat) :
    (publishDrop (recordApply state .conflictingOrInterrupted) position).saved = state.saved := by
  simp [publishDrop, recordApply]

theorem stale_snapshot_preserves_saved (state : PopState) (position : Nat)
    (stale : state.saved ≠ state.observed) :
    (publishDrop state position).saved = state.saved := by
  simp [publishDrop, stale]

theorem clean_apply_removes_selected (state : PopState) (position : Nat)
    (same : state.saved = state.observed) :
    (publishDrop (recordApply state .cleanAndSynced) position).saved =
      state.saved.eraseIdx position := by
  simp [publishDrop, recordApply, same]

end RgitSpec.Daily
