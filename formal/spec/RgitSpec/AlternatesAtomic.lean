import Init.Omega

/-! PWR-509: object alternates, atomic push and dissociated clones.

The model abstracts ref names and object IDs as natural numbers. Rust owns
parsing, filesystem effects and the wire protocol; these statements fix the
policy those implementations must refine. -/

namespace RgitSpec.AlternatesAtomic

/-- Alternates files of stores nested deeper than this are not read. -/
def maxNesting : Nat := 5

/-- The repository's own alternates file is read at depth zero. A store
listed by a file read at depth `d` sits at depth `d + 1`. -/
def readsAlternates (depth : Nat) : Bool := decide (depth ≤ maxNesting)

theorem stores_beyond_the_bound_list_nothing (depth : Nat)
    (h : maxNesting < depth) : readsAlternates depth = false := by
  simp [readsAlternates]
  omega

/-- Every store that contributes objects sits at most one level below the
deepest alternates file that is still read. -/
theorem contributing_stores_are_bounded (depth : Nat)
    (h : readsAlternates depth = true) : depth + 1 ≤ maxNesting + 1 := by
  simp [readsAlternates] at h
  omega

/-- One receive-pack command: replace `expected` by `new` at `name`.
`none` stands for an absent ref. -/
structure Update where
  name : Nat
  expected : Option Nat
  new : Option Nat

abbrev Refs := Nat → Option Nat

def permitted (refs : Refs) (update : Update) : Bool :=
  decide (refs update.name = update.expected)

def applyOne (refs : Refs) (update : Update) : Refs :=
  fun name => if name = update.name then update.new else refs name

def applyAll (refs : Refs) (batch : List Update) : Refs :=
  batch.foldl applyOne refs

/-- An atomic batch publishes every update when every expectation holds,
otherwise none of them. -/
def atomic (refs : Refs) (batch : List Update) : Refs :=
  if batch.all (permitted refs) then applyAll refs batch else refs

theorem atomic_is_all_or_nothing (refs : Refs) (batch : List Update) :
    atomic refs batch = refs ∨ atomic refs batch = applyAll refs batch := by
  unfold atomic
  split <;> simp

theorem rejected_batch_changes_nothing (refs : Refs) (batch : List Update)
    (h : batch.any (fun update => !permitted refs update) = true) :
    atomic refs batch = refs := by
  unfold atomic
  have hall : batch.all (permitted refs) = false := by
    rcases List.any_eq_true.mp h with ⟨update, member, rejected⟩
    cases hcase : batch.all (permitted refs) with
    | false => rfl
    | true =>
      have := List.all_eq_true.mp hcase update member
      simp_all
  simp [hall]

/-- The client withholds every command of an atomic push when any ref was
already rejected locally (non-fast-forward, stale lease, ...). -/
def sent {α : Type} (atomicPush : Bool) (rejected : List Bool) (updates : List α) :
    List α :=
  if atomicPush && rejected.any id then [] else updates

theorem atomic_local_rejection_sends_nothing {α : Type} (rejected : List Bool)
    (updates : List α) (h : rejected.any id = true) :
    sent true rejected updates = [] := by
  simp [sent, h]

/-- A dissociating clone runs entirely inside its private directory and
becomes visible only through the final rename. -/
inductive ClonePhase where
  | initialized | borrowed | fetched | copied | dissociated | published
  deriving DecidableEq

def destinationVisible : ClonePhase → Bool
  | .published => true
  | _ => false

def dissociatingAlternatesPresent : ClonePhase → Bool
  | .borrowed | .fetched | .copied => true
  | _ => false

theorem visible_dissociated_clone_has_no_alternates (phase : ClonePhase)
    (h : destinationVisible phase = true) :
    dissociatingAlternatesPresent phase = false := by
  cases phase <;> simp_all [destinationVisible, dissociatingAlternatesPresent]

end RgitSpec.AlternatesAtomic
