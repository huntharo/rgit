import Std

/-! PWR-509: atomic push.

The model abstracts ref names and object IDs as natural numbers. Rust owns
parsing, filesystem effects and the wire protocol; these statements fix the
policy those implementations must refine. -/

namespace RgitSpec.AlternatesAtomic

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

end RgitSpec.AlternatesAtomic
