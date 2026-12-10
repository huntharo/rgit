import Std

namespace RgitSpec.Bundle

def delimiter (byte : Nat) : Prop := byte = 61

def keyByte (byte : Nat) : Prop :=
  byte = 45 ∨ (97 ≤ byte ∧ byte ≤ 122)

def valueByte (byte : Nat) : Prop :=
  33 ≤ byte ∧ byte ≤ 126

theorem delimiter_not_in_key (byte : Nat) (h : delimiter byte) : ¬ keyByte byte := by
  unfold delimiter at h
  subst byte
  unfold keyByte
  omega

theorem key_bytes_are_visible {byte : Nat} (h : keyByte byte) : valueByte byte := by
  unfold keyByte at h
  unfold valueByte
  omega

theorem value_bytes_exclude_line_terminators {byte : Nat} (h : valueByte byte) :
    byte ≠ 0 ∧ byte ≠ 10 ∧ byte ≠ 13 := by
  unfold valueByte at h
  omega

end RgitSpec.Bundle
