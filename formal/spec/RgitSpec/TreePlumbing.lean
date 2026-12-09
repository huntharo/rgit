namespace RgitSpec.TreePlumbing

/-- Model an index rename using the lock identity, compared snapshot and
availability of every object named by the proposed index. -/
def publish (ownsLock sameIndex objectsReady : Bool) (old planned : Nat) : Nat :=
  if ownsLock && sameIndex && objectsReady then planned else old

theorem publication_is_whole (ownsLock sameIndex objectsReady : Bool)
    (old planned : Nat) :
    publish ownsLock sameIndex objectsReady old planned = old ∨
    publish ownsLock sameIndex objectsReady old planned = planned := by
  cases ownsLock <;> cases sameIndex <;> cases objectsReady <;> simp [publish]

theorem stale_index_preserves_old (ownsLock objectsReady : Bool) (old planned : Nat) :
    publish ownsLock false objectsReady old planned = old := by
  cases ownsLock <;> simp [publish]

theorem unavailable_object_preserves_old (ownsLock sameIndex : Bool) (old planned : Nat) :
    publish ownsLock sameIndex false old planned = old := by
  simp [publish]

/-- Before index publication, a worktree can contain either the old leaf
or its complete replacement. Reset accepts an already materialized target. -/
def recoverLeaf (old planned observed : Nat) : Option Nat :=
  if observed = old ∨ observed = planned then some planned else none

theorem retry_converges (old planned observed : Nat)
    (h : observed = old ∨ observed = planned) :
    recoverLeaf old planned observed = some planned := by
  simp [recoverLeaf, h]

structure Repository where
  refs : Nat
  worktree : Nat
  index : Nat
  objects : List Nat

def storeMerge (repo : Repository) (objects : List Nat) : Repository :=
  { repo with objects := objects ++ repo.objects }

theorem merge_writes_only_objects (repo : Repository) (objects : List Nat) :
    (storeMerge repo objects).refs = repo.refs ∧
    (storeMerge repo objects).index = repo.index ∧
    (storeMerge repo objects).worktree = repo.worktree := by
  exact ⟨rfl, rfl, rfl⟩

/-- Reserve one matching slot per bounded signature key and commit. -/
def candidateBudget (rightCount keys window : Nat) : Nat :=
  rightCount * keys * (window + window)

theorem doubling_series_doubles_candidate_budget (rightCount keys window : Nat) :
    candidateBudget (rightCount + rightCount) keys window =
    candidateBudget rightCount keys window + candidateBudget rightCount keys window := by
  simp [candidateBudget, Nat.add_mul]

end RgitSpec.TreePlumbing
