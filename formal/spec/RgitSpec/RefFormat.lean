import RgitSpec.Queries

namespace RgitSpec.RefFormat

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
