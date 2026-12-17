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

/-- Only the owner execute bit of the three octal permission digits matters. -/
theorem tree_user_executable (owner group other : Nat)
    (g : group < 8) (o : other < 8) :
    (48 + owner) % 2 = 1 ↔ (64 * owner + 8 * group + other).testBit 6 = true := by
  simp [Nat.testBit_eq_decide_div_mod_eq]
  omega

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

/-- HTTP, HTTPS and SSH precede the read-only daemon tag (3). -/
theorem push_scheme : ∀ tag : Fin 256,
    tag.val ∈ [0, 1, 2] ↔ tag.val < 3 := by decide +kernel

theorem merge_space : ∀ b : Fin 256,
    b.val ∈ [9, 10, 11, 12, 13, 32] ↔
    b.val = 32 ∨ (9 ≤ b.val ∧ b.val ≤ 13) := by decide +kernel

/-- A suffix length cannot change its value tag, even across a byte boundary. -/
theorem reftable_suffix (len tag : Nat) (valid : tag < 8) :
    ((len * 8 + tag) % 256) % 8 = tag ∧ (len * 8 + tag) / 8 = len := by
  rw [Nat.mod_mod_of_dvd _ (by decide : 8 ∣ 256), Nat.add_comm,
    Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt valid, Nat.add_mul_div_right _ _ (by decide),
    Nat.div_eq_of_lt valid, Nat.zero_add]
  exact ⟨rfl, rfl⟩

def lowerHexValue (b : Nat) : Nat :=
  if 48 ≤ b ∧ b ≤ 57 then b - 48 else
  if 97 ≤ b ∧ b ≤ 102 then b - 87 else 255

theorem oid_digit : ∀ b : Fin 256,
    let digit := lowerHexValue b.val
    (digit < 16 ↔ (48 ≤ b.val ∧ b.val ≤ 57) ∨ (97 ≤ b.val ∧ b.val ≤ 102)) ∧
    (digit < 16 → (if digit < 10 then 48 else 87) + digit = b.val) ∧
    (16 ≤ digit → digit = 255) := by decide +kernel

def sortSuffix (mode : Nat) : Nat := if mode = 0 then 47 else 0

/-- Neither synthetic sort suffix can appear in a path component.
The leading-dot rule adds a separate restriction for ref components. -/
theorem component_boundaries :
    (∀ b : Fin 256, b.val ∉ [0, 47, 58, 92] ∧ b.val ≠ 46 ↔ b.val ∉ [0, 46, 47, 58, 92]) ∧
    (∀ mode : Fin 256, sortSuffix mode.val ∈ [0, 47, 58, 92] ∧
      (sortSuffix mode.val > 46 ↔ mode.val = 0)) := by decide +kernel

theorem optional_extension : ∀ b : Fin 256,
    (65 ≤ b.val ∧ b.val ≤ 90) ↔ (65 ≤ b.val ∧ b.val - 65 < 26) := by decide +kernel

/-- Generation occupies the upper bits of the time word. In the DAG mark,
the covered bit excludes even a node reached from both tips. -/
theorem graph_fields (generation time : Nat) (bound : time < 4) :
    ((generation * 4 + time) % 256) % 4 = time ∧
    (∀ mark : Fin 256, (mark.val.testBit 2 = true ↔ 4 ≤ mark.val % 8) ∧
      (mark.val % 4 = 3 ∧ mark.val.testBit 2 = false ↔ mark.val % 8 = 3)) := by
  constructor
  · rw [Nat.mod_mod_of_dvd _ (by decide : 4 ∣ 256), Nat.add_comm,
      Nat.add_mul_mod_self_right, Nat.mod_eq_of_lt bound]
  · decide +kernel

theorem pack_size_shift : ∀ shift : Fin 256,
    shift.val < 64 ↔ 2 ^ shift.val < (2 : Nat) ^ 64 := by decide +kernel

theorem double_padding : ∀ sextet : Fin 64,
    sextet.val % 16 = 0 ↔ sextet.val ∈ [0, 16, 32, 48] := by decide +kernel

theorem head_target_match : ∀ flags : Fin 256,
    (flags.val.testBit 1 = true ↔ 2 ≤ flags.val % 4) ∧
    (flags.val.testBit 1 = true → flags.val % 4 ≠ 0) := by decide +kernel

end RgitSpec.AnnealBytes
