namespace RgitSpec.Ergonomics

inductive Replay where
  | publish
  | alreadyPublished
  | refuse
  deriving DecidableEq

/-- The model treats observed bytes and index images as exact values.
Publication assumes the corresponding lock and anchored target identity
remain held across comparison, synced rename and directory sync. -/
def replay (before after observed : Nat) : Replay :=
  if observed = after then .alreadyPublished
  else if observed = before then .publish
  else .refuse

theorem replay_refuses_foreign_image (before after observed : Nat)
    (hBefore : observed ≠ before) (hAfter : observed ≠ after) :
    replay before after observed = .refuse := by
  simp [replay, hBefore, hAfter]

theorem replay_accepts_published_image_once (before after : Nat) :
    replay before after after = .alreadyPublished := by
  simp [replay]

/-- Pending automatic staging is discarded if the commit never published.
The model abstracts the ref CAS and assumes the staged objects are durable. -/
def recoverCommitIndex (committed : Bool) (before after observed : Nat) : Replay :=
  if committed then replay before after observed
  else if observed = before then .alreadyPublished
  else .refuse

theorem unpublished_commit_cannot_publish_index (before after observed : Nat) :
    recoverCommitIndex false before after observed ≠ .publish := by
  simp only [recoverCommitIndex, Bool.false_eq_true, ↓reduceIte]
  split <;> decide

end RgitSpec.Ergonomics
