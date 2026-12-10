import RgitSpec.Queries

namespace RgitSpec.RefFormat

/-- `%(if)` conditions over the rendered test text. The text is modeled as
the list of its bytes; `blank` holds when every byte is ASCII whitespace. -/
inductive Condition where
  | nonEmpty
  | equals (value : List Nat)
  | notEquals (value : List Nat)

def blank (text : List Nat) : Bool :=
  text.all fun byte => byte == 32 || (9 ≤ byte && byte ≤ 13)

def chosen : Condition → List Nat → Bool
  | .nonEmpty, text => !blank text
  | .equals value, text => text == value
  | .notEquals value, text => text != value

/-- `%(if:equals=v)` and `%(if:notequals=v)` pick complementary branches,
so each rendered row takes exactly one of `%(then)` and `%(else)`. -/
theorem equals_notequals_complement (value text : List Nat) :
    chosen (.notEquals value) text = !chosen (.equals value) text := by
  simp only [chosen, bne]

/-- Whitespace alone never satisfies a plain `%(if)`. -/
theorem whitespace_is_empty_condition :
    chosen .nonEmpty [32, 9, 10] = false := by
  decide

/-- `refname:lstrip=n` keeps the components after the first `n`; an
`rstrip` that keeps `n` leading components is its complement. -/
def lstrip (n : Nat) (components : List α) : List α := components.drop n

def rstripKeep (n : Nat) (components : List α) : List α := components.take n

theorem strip_partition (n : Nat) (components : List α) :
    rstripKeep n components ++ lstrip n components = components := by
  simp [rstripKeep, lstrip]

/-- Side filters for a symmetric range. A commit is reachable from the left
tip, the right tip, or both. -/
def leftOnly (left right : Bool) : Bool := left && !right

def rightOnly (left right : Bool) : Bool := right && !left

/-- `--left-only` and `--right-only` partition `A...B`: their union is the
symmetric range and they never select the same commit. -/
theorem left_right_partition_symmetric_range (left right : Bool) :
    RgitSpec.Queries.symmetricRange left right = (leftOnly left right || rightOnly left right) ∧
      (leftOnly left right && rightOnly left right) = false := by
  cases left <;> cases right <;> decide

end RgitSpec.RefFormat
