namespace RgitSpec.RepositoryLifecycle

/-- The quarantine holds a candidate pack until validation. The replacement
    index makes that pack discoverable before refs can name its objects. -/
inductive ImportPhase where
  | quarantine
  | verified
  | installed
  | published
  deriving DecidableEq

def visible (phase : ImportPhase) (original incoming : List Nat) : List Nat :=
  match phase with
  | .quarantine | .verified => original
  | .installed | .published => original ++ incoming

def named (phase : ImportPhase) (original incoming : List Nat) : List Nat :=
  match phase with
  | .quarantine | .verified | .installed => original
  | .published => incoming

theorem quarantine_keeps_original_store (oldObjects newObjects oldRefs newRefs : List Nat) :
    visible .quarantine oldObjects newObjects = oldObjects ∧
    named .quarantine oldRefs newRefs = oldRefs := by
  exact ⟨rfl, rfl⟩

theorem published_names_resolve_at_every_cut
    (phase : ImportPhase) (oldObjects newObjects oldRefs newRefs : List Nat)
    (oldConnected : ∀ id ∈ oldRefs, id ∈ oldObjects)
    (newConnected : ∀ id ∈ newRefs, id ∈ oldObjects ++ newObjects) :
    ∀ id ∈ named phase oldRefs newRefs, id ∈ visible phase oldObjects newObjects := by
  cases phase with
  | quarantine => exact oldConnected
  | verified => exact oldConnected
  | installed =>
    intro id found
    exact List.mem_append_left _ (oldConnected id found)
  | published => exact newConnected

/-- Pruning replaces a loose name only after a verified pack contains it.
    Reachability may change after the selection snapshot. -/
def prune (loose packed : List Nat) (expired : Nat → Bool) : List Nat :=
  loose.filter (fun id => !(expired id && packed.contains id))

theorem prune_retains_unexpired (loose packed : List Nat) (expired : Nat → Bool)
    (id : Nat) (present : id ∈ loose) (unexpired : expired id = false) :
    id ∈ prune loose packed expired := by
  simp [prune, present, unexpired]

theorem prune_preserves_addressability (loose packed : List Nat) (expired : Nat → Bool)
    (id : Nat) (present : id ∈ loose) :
    id ∈ prune loose packed expired ∨ id ∈ packed := by
  by_cases replacement : id ∈ packed
  · exact Or.inr replacement
  · left
    simp [prune, present, replacement]

end RgitSpec.RepositoryLifecycle
