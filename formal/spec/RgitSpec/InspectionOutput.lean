import Std

namespace RgitSpec.InspectionOutput

/-- Replace the current slot with its parents and retain one lane per destination. -/
def outgoing (left parents right : List Nat) : List Nat :=
  (left ++ parents ++ right).eraseDups

theorem outgoing_preserves_parent (left parents right : List Nat)
    (parent : Nat) (member : parent ∈ parents) :
    parent ∈ outgoing left parents right := by
  simp [outgoing, List.mem_eraseDups, member]

end RgitSpec.InspectionOutput
