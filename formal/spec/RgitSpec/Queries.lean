namespace RgitSpec.Queries

/-- A revision range is computed from reachability, independent of traversal
order, timestamps, hash format, and the reference storage format. -/
def symmetricRange (left right : Bool) : Bool :=
  (left || right) && !(left && right)

theorem symmetric_range_excludes_common :
    symmetricRange true true = false := by
  rfl

theorem symmetric_range_includes_either_side :
    symmetricRange true false = true ∧ symmetricRange false true = true := by
  decide

/-- Only a present, clean tracked leaf may be pruned. -/
def mayPrune (present equalToIndexed : Bool) : Bool :=
  present && equalToIndexed

theorem dirty_sparse_leaf_survives (present : Bool) :
    mayPrune present false = false := by
  cases present <;> rfl

/-- The desired projection is recorded before the worktree may change.
Each completion bit represents one acknowledged publication. -/
inductive SparsePhase where
  | planned | journal | worktree | patterns | config | index | settled

def journalVisible : SparsePhase → Bool
  | .planned | .settled => false
  | .journal | .worktree | .patterns | .config | .index => true

def indexPublished : SparsePhase → Bool
  | .index | .settled => true
  | .planned | .journal | .worktree | .patterns | .config => false

def worktreeAttempted : SparsePhase → Bool
  | .planned | .journal => false
  | .worktree | .patterns | .config | .index | .settled => true

theorem sparse_interruption_keeps_recovery_intent (phase : SparsePhase)
    (worktree : worktreeAttempted phase = true)
    (index : indexPublished phase = false) :
    journalVisible phase = true := by
  cases phase <;> simp_all [worktreeAttempted, indexPublished, journalVisible]

end RgitSpec.Queries
