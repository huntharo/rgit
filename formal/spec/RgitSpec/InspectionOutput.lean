import Std

namespace RgitSpec.InspectionOutput

/-- Replace the current slot with its parents and retain one lane per destination. -/
def outgoing (left parents right : List Nat) : List Nat :=
  (left ++ parents ++ right).eraseDups

theorem outgoing_preserves_parent (left parents right : List Nat)
    (parent : Nat) (member : parent ∈ parents) :
    parent ∈ outgoing left parents right := by
  simp [outgoing, List.mem_eraseDups, member]

/-- Finding a whitespace problem and finding a difference are independent. -/
def diffStatus (reportDifference different problem : Bool) : Nat :=
  (if reportDifference && different then 1 else 0) + (if problem then 2 else 0)

theorem check_failure_sets_bit (reportDifference different : Bool) :
    diffStatus reportDifference different true ≥ 2 := by
  cases reportDifference <;> cases different <;> decide

theorem standalone_difference_is_one (different : Bool) :
    diffStatus true different false = (if different then 1 else 0) := by
  cases different <;> decide

end RgitSpec.InspectionOutput
