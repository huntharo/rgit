namespace RgitSpec.SigningWorktree

structure SignerPolicy where
  keyMatches : Bool
  permitsGit : Bool
  validAfter : Option Int
  validBefore : Option Int

def accepts (policy : SignerPolicy) (seconds : Int) : Prop :=
  policy.keyMatches = true ∧ policy.permitsGit = true ∧
  (∀ minimum ∈ policy.validAfter, minimum ≤ seconds) ∧
  (∀ maximum ∈ policy.validBefore, seconds ≤ maximum)

theorem accepted_signature_needs_git_and_valid_key
    (policy : SignerPolicy) (seconds : Int) (accepted : accepts policy seconds) :
    policy.keyMatches = true ∧ policy.permitsGit = true ∧
      (∀ minimum ∈ policy.validAfter, minimum ≤ seconds) ∧
      (∀ maximum ∈ policy.validBefore, seconds ≤ maximum) :=
  accepted

structure Registration where
  locked : Bool
  gitfileExists : Bool
  recent : Bool

def prune (entry : Registration) : Bool :=
  !entry.locked && !entry.gitfileExists && !entry.recent

theorem prune_preserves_locked_present_and_recent (entry : Registration)
    (hProtected : entry.locked = true ∨ entry.gitfileExists = true ∨ entry.recent = true) :
    prune entry = false := by
  rcases hProtected with h | h | h <;> simp [prune, h]

inductive MoveStep where
  | beforeRename
  | afterRename
  | afterRegistration
  deriving DecidableEq

def filesystemPath (oldPath newPath : Nat) : MoveStep → Nat
  | .beforeRename => oldPath
  | _ => newPath

def registrationPath (oldPath newPath : Nat) : MoveStep → Nat
  | .afterRegistration => newPath
  | _ => oldPath

/-- The forward gitfile remains valid under either spelling. On interruption
    between renames, the reverse link is repairable from that gitfile. -/
theorem move_reverse_link_follows_directory
    (oldPath newPath : Nat) (step : MoveStep) :
    registrationPath oldPath newPath step = filesystemPath oldPath newPath step ∨
    (step = .afterRename ∧ registrationPath oldPath newPath step = oldPath ∧
      filesystemPath oldPath newPath step = newPath) := by
  cases step <;> simp [registrationPath, filesystemPath]

end RgitSpec.SigningWorktree
