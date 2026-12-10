namespace RgitSpec.Interactive

/-- A resume starts at the durable cursor. The cursor advances before the
process receives control, so recovery observes the successor after a cut. -/
def dispatchExec (cursor : Nat) (trusted literal : Bool) : Option Nat :=
  if trusted && literal then some (cursor + 1) else none

theorem exec_requires_trust_and_records_successor
    {cursor next : Nat} {trusted literal : Bool}
    (dispatch : dispatchExec cursor trusted literal = some next) :
    trusted = true ∧ literal = true ∧ next = cursor + 1 := by
  cases trusted <;> cases literal <;> simp [dispatchExec] at dispatch ⊢
  exact dispatch.symm

/-- An external verifier must agree across its exit status and its
machine-readable evidence. -/
def acceptSignature (exitOk good valid sameKey live trusted : Bool) : Bool :=
  exitOk && good && valid && sameKey && live && trusted

theorem status_and_exit_must_agree
    {exitOk good valid sameKey live trusted : Bool}
    (accepted : acceptSignature exitOk good valid sameKey live trusted = true) :
    exitOk = true ∧ good = true ∧ valid = true ∧ sameKey = true ∧
      live = true ∧ trusted = true := by
  simpa [acceptSignature, Bool.and_eq_true, and_assoc] using accepted

/-- Patch choices refer to the captured destination image. -/
def selectedImage [DecidableEq Image] (before selected observed : Image) : Option Image :=
  if observed = before then some selected else none

theorem patch_selection_requires_captured_preimage
    {Image : Type} [DecidableEq Image] {before selected observed installed : Image}
    (publication : selectedImage before selected observed = some installed) :
    observed = before ∧ installed = selected := by
  unfold selectedImage at publication
  split at publication
  · rename_i same
    cases publication
    exact ⟨same, rfl⟩
  · contradiction

end RgitSpec.Interactive
