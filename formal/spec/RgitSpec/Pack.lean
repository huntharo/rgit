import Std

namespace RgitSpec.Pack

def entryType (byte : Nat) : Nat := byte / 16 % 8
def sizeNibble (byte : Nat) : Nat := byte % 16
def offsetDigit (byte : Nat) : Nat := byte % 128

def offsetStep (distance byte : Nat) : Nat :=
  (distance + 1) * 128 + offsetDigit byte

def validDeltaBase (recordOffset distance : Nat) : Prop :=
  0 < distance ∧ 12 + distance ≤ recordOffset

theorem header_fields_bounded (byte : Nat) :
    entryType byte < 8 ∧ sizeNibble byte < 16 := by
  exact ⟨Nat.mod_lt _ (by decide), Nat.mod_lt _ (by decide)⟩

theorem offset_step_retains_digit (distance byte : Nat) :
    offsetStep distance byte % 128 = offsetDigit byte := by
  simp [offsetStep, offsetDigit, Nat.add_mod]

theorem delta_base_precedes_record {recordOffset distance : Nat}
    (valid : validDeltaBase recordOffset distance) :
    12 ≤ recordOffset - distance ∧ recordOffset - distance < recordOffset := by
  obtain ⟨positive, bound⟩ := valid
  omega

end RgitSpec.Pack
