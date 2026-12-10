namespace RgitSpec.Filter

inductive Response (Data : Type) where
  | converted (data : Data)
  | failure

/-- A clean result destined for the index or a smudge result for a worktree
projection. Optional filter failure preserves exactly the input bytes. -/
def prepare (required : Bool) (input : Data) (response : Response Data) : Option Data :=
  match response with
  | .converted data => some data
  | .failure => if required then none else some input

theorem required_failure_refuses (input : Data) :
    prepare true input .failure = none := rfl

theorem optional_failure_preserves_input (input : Data) :
    prepare false input .failure = some input := rfl

inductive Replay (Data : Type) where
  | applyImage (data : Data)
  | alreadyApplied
  | changed

/-- Replay trusts two validated images supplied by the journal. Its only
external observation is the current filesystem image. -/
def replay [DecidableEq Data] (before after observed : Data) : Replay Data :=
  if observed = after then .alreadyApplied
  else if observed = before then .applyImage after
  else .changed

theorem replay_only_installs_prepared_image [DecidableEq Data] {before after observed data : Data}
    (replayed : replay before after observed = .applyImage data) :
    observed = before ∧ data = after := by
  unfold replay at replayed
  split at replayed
  · contradiction
  · split at replayed
    · rename_i matching
      cases replayed
      exact ⟨matching, rfl⟩
    · contradiction

end RgitSpec.Filter
