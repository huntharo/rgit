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

def layerEnd (base rows : Nat) : Nat :=
  if base + rows < 0x70000000 then base + rows else 0

theorem split_bounds (bases base rows localRow : Nat)
    (header : bases < 2^8) (inside : localRow < rows)
    (accepted : layerEnd base rows ≠ 0) :
    bases ≤ 255 ∧ base + localRow < layerEnd base rows ∧
    layerEnd base rows ≤ 1879048191 ∧ base + localRow < 0x70000000 := by
  unfold layerEnd at *
  split at accepted <;> simp_all <;> omega

theorem address_limit (n : Nat) :
    layerEnd 0 n = n ↔ n ≤ 1879048191 := by
  unfold layerEnd
  split <;> omega

/-- A path follows zero or more child-to-parent steps. -/
inductive Path : Nat → Nat → Prop where
  | here (g : Nat) : Path g g
  | step {maxParent parent target : Nat} (edge : parent ≤ maxParent)
      (bound : parent ≤ 0x3fffffff) (rest : Path parent target) :
      Path (generation maxParent) target

theorem pruning_under_saturation (g target : Nat) (below : g < target) :
    ¬ Path g target := by
  intro path
  suffices target ≤ g by omega
  clear below
  induction path with
  | here => exact Nat.le_refl _
  | step edge bound _ ih => unfold generation; omega

theorem saturated_level (parent : Nat) (full : 0x3fffffff ≤ parent) :
    generation parent = 0x3fffffff ∧ generation (generation parent) = generation parent := by
  unfold generation
  omega

def dateOffset (encoded wide : Nat) : Nat :=
  if encoded < 2^31 then encoded else wide

theorem corrected_offset (index wide : Nat) (fits : index < 2^31) (wideFits : wide < 2^64) :
    dateOffset index wide = index ∧ dateOffset (2^31 + index) wide = wide ∧
    (2^31 + index) % 2^31 = index ∧ dateOffset (2^31 + index) wide < 2^64 := by
  unfold dateOffset
  split <;> split <;> omega

theorem timestamp_width (hi low : Nat) (lowFits : low < 2^32) :
    hi % 4 * 2^32 + low < 2^34 := by omega

end RgitSpec.CommitGraph
