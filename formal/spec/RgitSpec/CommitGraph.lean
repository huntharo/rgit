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

/-- A packed copy is available only after both its contents and name are durable. -/
def survives (loose packSynced indexPublished pruneRequested : Bool) : Bool :=
  let packed := packSynced && indexPublished
  packed || (loose && !(pruneRequested && packed))

theorem loose_copy_survives_publication_interruptions
    (packSynced indexPublished pruneRequested : Bool) :
    survives true packSynced indexPublished pruneRequested = true := by
  cases packSynced <;> cases indexPublished <;> cases pruneRequested <;> rfl

end RgitSpec.CommitGraph
