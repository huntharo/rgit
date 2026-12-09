namespace RgitSpec.PatchExchange

/-- A journal records the complete preimage and postimage of each destination.
The file and index primitives publish one complete image at a time. -/
def replayLeaf (old new observed : Nat) : Option Nat :=
  if observed = new then some new
  else if observed = old then some new
  else none

theorem replay_old_or_published (old new observed : Nat)
    (h : observed = old ∨ observed = new) :
    replayLeaf old new observed = some new := by
  rcases h with h | h <;> subst observed <;> simp [replayLeaf]

theorem replay_refuses_foreign (old new observed : Nat)
    (hOld : observed ≠ old) (hNew : observed ≠ new) :
    replayLeaf old new observed = none := by
  simp [replayLeaf, hOld, hNew]

/-- A mailbox records the next commit ID before checkout or ref publication.
If the tip already contains that ID, advancing the cursor avoids a second
publication. Any unrelated tip needs operator intervention. -/
inductive MailRecovery where
  | publish
  | advance
  | refuse
  deriving DecidableEq

def recoverMail (old desired actual : Option Nat) : MailRecovery :=
  if actual = desired then .advance
  else if actual = old then .publish
  else .refuse

theorem published_mail_is_not_replayed (old desired : Option Nat) :
    recoverMail old desired desired = .advance := by
  simp [recoverMail]

theorem foreign_tip_is_never_replayed (old desired actual : Option Nat)
    (hOld : actual ≠ old) (hNew : actual ≠ desired) :
    recoverMail old desired actual = .refuse := by
  simp [recoverMail, hOld, hNew]

/-- A locked batch compares all observations before authorizing a mutation.
A files backend can expose successive renames after this preflight. -/
def canPublish (locked commit allMatch : Bool) : Bool :=
  locked && commit && allMatch

theorem failed_batch_expectation_prevents_publication (locked commit : Bool) :
    canPublish locked commit false = false := by
  cases locked <;> cases commit <;> rfl

end RgitSpec.PatchExchange
