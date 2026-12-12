import Init.Omega

namespace RgitSpec.CommitGraph

def terminalEdge (byte : Nat) : Prop := 128 ≤ byte

theorem extra_edge_marker (positionByte : Nat) (fits : positionByte < 128) :
    ¬ terminalEdge positionByte ∧ terminalEdge (positionByte + 128) := by
  constructor <;> unfold terminalEdge <;> omega

def generation (maximumParent : Nat) : Nat :=
  min 1073741823 (maximumParent + 1)

theorem generation_advances_before_saturation (parent maximumParent : Nat)
    (parentBound : parent ≤ maximumParent) (room : maximumParent < 1073741823) :
    parent < generation maximumParent := by
  unfold generation
  omega

end RgitSpec.CommitGraph
