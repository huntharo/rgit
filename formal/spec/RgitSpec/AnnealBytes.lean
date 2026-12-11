import Init.Data.Nat.Bitwise.Lemmas
import Init.Omega

namespace RgitSpec.AnnealBytes

theorem index_assume_valid {flags : Nat} (byte : flags < 256) :
    flags.testBit 7 = true ↔ 128 ≤ flags := by
  simp [Nat.testBit_eq_decide_div_mod_eq]
  omega

theorem index_extended (flags : Nat) :
    flags.testBit 6 = true ↔ 64 ≤ flags % 128 := by
  simp [Nat.testBit_eq_decide_div_mod_eq]
  omega

/-- The stage is independent of both top flag bits and the name-length nibble. -/
theorem index_stage (flags : Nat) :
    (flags >>> 4) &&& 3 = (flags % 64) / 16 := by
  rw [Nat.shiftRight_eq_div_pow]
  change (flags / 16) &&& (2 ^ 2 - 1) = (flags % 64) / 16
  rw [Nat.and_two_pow_sub_one_eq_mod]
  omega

private theorem take_until (separator : Nat) (field rest : List Nat)
    (clean : ∀ b ∈ field, b ≠ separator) :
    (field ++ separator :: rest).takeWhile (· != separator) = field := by
  induction field with
  | nil => simp
  | cons head tail ih =>
    have head_ne := clean head (by simp)
    have tail_clean : ∀ b ∈ tail, b ≠ separator :=
      fun b hb => clean b (List.mem_cons_of_mem head hb)
    simp [head_ne, ih tail_clean]

theorem tree_mode_separator (mode name oid : List Nat)
    (clean : ∀ b ∈ mode, b ≠ 32) :
    (mode ++ 32 :: (name ++ 0 :: oid)).takeWhile (· != 32) = mode :=
  take_until 32 mode (name ++ 0 :: oid) clean

theorem tree_name_terminator (name oid : List Nat) (clean : ∀ b ∈ name, b ≠ 0) :
    (name ++ 0 :: oid).takeWhile (· != 0) = name :=
  take_until 0 name oid clean

theorem resolve_undo_field_terminator (field rest : List Nat) (clean : ∀ b ∈ field, b ≠ 0) :
    (field ++ 0 :: rest).takeWhile (· != 0) = field :=
  take_until 0 field rest clean

theorem resolve_undo_mode_digit (byte : Nat) :
    (∃ digit : Nat, digit < 8 ∧ byte = 48 + digit) ↔ 48 ≤ byte ∧ byte ≤ 55 := by
  constructor
  · rintro ⟨digit, hDigit, rfl⟩
    omega
  · intro bounds
    refine ⟨byte - 48, ?_, ?_⟩ <;> omega

theorem write_head_lock (flags : Nat) :
    (flags.testBit 0 || flags.testBit 1) = true ↔ flags % 4 ≠ 0 := by
  simp [Nat.testBit_eq_decide_div_mod_eq]
  omega

end RgitSpec.AnnealBytes
