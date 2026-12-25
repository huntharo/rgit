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

/-- Shift-left by a 7-bit digit fits in 64 bits iff the shift is below 64 and
the digit does not exceed the shifted maximum; the all-ones sentinel is never
produced by a valid 7-bit contribution. -/
theorem pack_size_digit_exact (shift raw : Nat) :
    let d := raw % 128
    ((shift < 64 ∧ d * 2 ^ shift < 2 ^ 64) ↔
      (shift < 64 ∧ d ≤ (2 ^ 64 - 1) / 2 ^ shift)) ∧
    (shift < 64 ∧ d * 2 ^ shift < 2 ^ 64 → d * 2 ^ shift ≠ 2 ^ 64 - 1) := by
  intro d
  have hd : d < 128 := Nat.mod_lt raw (by decide)
  constructor
  · constructor
    · rintro ⟨hShift, hFit⟩
      refine ⟨hShift, ?_⟩
      have hPos : 0 < 2 ^ shift := Nat.two_pow_pos shift
      exact (Nat.le_div_iff_mul_le hPos).mpr (by omega)
    · rintro ⟨hShift, hLe⟩
      refine ⟨hShift, ?_⟩
      have hPos : 0 < 2 ^ shift := Nat.two_pow_pos shift
      have hMul : d * 2 ^ shift ≤ 2 ^ 64 - 1 := (Nat.le_div_iff_mul_le hPos).mp hLe
      omega
  · rintro ⟨hShift, _⟩
    cases shift with
    | zero =>
      simp only [Nat.pow_zero, Nat.mul_one]
      omega
    | succ s =>
      have hEven : (d * 2 ^ (s + 1)) % 2 = 0 := by
        rw [Nat.pow_succ, ← Nat.mul_assoc]
        exact Nat.mul_mod_left _ 2
      intro hEq
      have hOdd : (2 ^ 64 - 1) % 2 = 1 := by decide
      rw [hEq] at hEven
      omega

/-- A biased pack OFS_DELTA step fits in 64 bits iff the prefix is strictly
below 2^57 - 1, and every valid result is at least 128 (disjoint from 0). -/
theorem pack_offset_digit_exact (distance raw : Nat) :
    (128 * (distance + 1) + raw % 128 < 2 ^ 64 ↔ distance < 2 ^ 57 - 1) ∧
    128 ≤ 128 * (distance + 1) + raw % 128 := by
  have hMod : raw % 128 < 128 := Nat.mod_lt raw (by decide)
  refine ⟨⟨fun h => by omega, fun h => by omega⟩, by omega⟩

private theorem or_lt_sixteen (x y : Nat) :
    (x ||| y) < 16 ↔ x < 16 ∧ y < 16 := by
  have shift_zero : ∀ n : Nat, n < 16 ↔ n >>> 4 = 0 := by
    intro n
    rw [Nat.shiftRight_eq_div_pow]
    exact ⟨fun h => by omega, fun h => by omega⟩
  rw [shift_zero (x ||| y), shift_zero x, shift_zero y, Nat.shiftRight_or_distrib]
  exact Nat.or_eq_zero_iff

/-- Four pkt-line digits are all valid nibbles iff their bitwise union is
below 16; valid control and payload lengths are disjoint from both 3 and
the all-ones invalid-digit sentinel. -/
theorem pktline_checked_length_exact (a b c d : Nat) :
    ((((a ||| b) ||| c) ||| d) < 16 ↔ a < 16 ∧ b < 16 ∧ c < 16 ∧ d < 16) ∧
    (a < 16 ∧ b < 16 ∧ c < 16 ∧ d < 16 →
      let n := ((a * 16 + b) * 16 + c) * 16 + d
      n = a * 4096 + b * 256 + c * 16 + d ∧ n < 65536 ∧
      ((n ≤ 2 ∨ (4 ≤ n ∧ n ≤ 65520)) → n ≠ 3 ∧ n ≠ 2 ^ 64 - 1)) := by
  constructor
  · rw [or_lt_sixteen, or_lt_sixteen, or_lt_sixteen]
    exact ⟨fun ⟨⟨⟨ha, hb⟩, hc⟩, hd⟩ => ⟨ha, hb, hc, hd⟩,
      fun ⟨ha, hb, hc, hd⟩ => ⟨⟨⟨ha, hb⟩, hc⟩, hd⟩⟩
  · rintro ⟨ha, hb, hc, hd⟩
    dsimp only
    refine ⟨by omega, by omega, fun hValid => ?_⟩
    rcases hValid with hCtrl | ⟨hLo, hHi⟩
    · exact ⟨by omega, by omega⟩
    · exact ⟨by omega, by omega⟩

/-- A positive u16 restart count with room for a record yields a trailer width
of at least 5 bytes that fits strictly inside the available block region. -/
theorem reftable_restart_bytes_exact (available count : Nat) :
    1 ≤ count ∧ count < 2 ^ 16 ∧ 3 * count + 3 ≤ available →
      5 ≤ 2 + 3 * count ∧ 2 + 3 * count < available ∧ 2 + 3 * count < 2 ^ 64 := by
  rintro ⟨h1, h2, h3⟩
  exact ⟨by omega, by omega, by omega⟩

/-- Index entry span rounds up after the mandatory NUL terminator to an 8-byte
boundary, matching floor-to-8 plus 8 and fitting in 64 bits iff the unpadded
length is at most 2^64 - 9. -/
theorem index_entry_span_exact (fixed path : Nat) :
    let span := ((fixed + path + 1 + 7) / 8) * 8
    span = ((fixed + path) / 8) * 8 + 8 ∧
    span % 8 = 0 ∧
    fixed + path + 1 ≤ span ∧
    (span < 2 ^ 64 ↔ fixed + path ≤ 2 ^ 64 - 9) ∧
    8 ≤ span := by
  dsimp only
  refine ⟨by omega, by omega, by omega, ⟨fun h => by omega, fun h => by omega⟩, by omega⟩

/-- A reftable varint continuation fits in 64 bits iff the 7-bit digit and
accumulator sum to at most 2^57 - 2, leaving 7 zero low bits and staying
disjoint from the 0 overflow sentinel. -/
theorem reftable_continuation_exact (digit value : Nat) :
    let next := 128 * (value + digit + 1)
    ((digit < 128 ∧ next < 2 ^ 64) ↔ (digit < 128 ∧ value + digit ≤ 2 ^ 57 - 2)) ∧
    next % 128 = 0 ∧ 128 ≤ next := by
  dsimp only
  refine ⟨⟨fun ⟨h1, h2⟩ => ⟨h1, by omega⟩, fun ⟨h1, h2⟩ => ⟨h1, by omega⟩⟩, by omega, by omega⟩

/-- A contiguous bounded commit-graph chunk reconstructs its end offset
exactly, preserves zero width for empty chunks, and is disjoint from the
all-ones sentinel. -/
theorem commit_graph_chunk_span_exact (cursor start stop limit : Nat) :
    start = cursor ∧ cursor ≤ stop ∧ stop ≤ limit ∧ stop - cursor < 2 ^ 64 - 1 →
      cursor + (stop - cursor) = stop ∧ stop - cursor ≠ 2 ^ 64 - 1 ∧
      (stop = cursor → stop - cursor = 0) := by
  rintro ⟨h1, h2, h3, h4⟩
  exact ⟨by omega, by omega, fun hEq => by omega⟩

/-- Corrected commit dates satisfy both the commit timestamp floor and strict
parent ordering whenever the parent date can advance without u64 overflow. -/
theorem commit_graph_corrected_date_exact (parent time : Nat) (ht : time < 2 ^ 64) :
    (max time (parent + 1) < 2 ^ 64 ↔ parent < 2 ^ 64 - 1) ∧
    (parent < 2 ^ 64 - 1 →
      1 ≤ max time (parent + 1) ∧
      time ≤ max time (parent + 1) ∧
      parent < max time (parent + 1)) := by
  refine ⟨⟨fun h => by omega, fun h => by omega⟩, fun h => ⟨by omega, by omega, by omega⟩⟩

/-- Decimal size accumulation fits in 64 bits iff the prefix is strictly below
floor((2^64 - 1)/10) or equals it with digit at most 5. -/
theorem oid_decimal_step_exact (base digit : Nat) :
    (digit < 10 ∧ 10 * base + digit < 2 ^ 64) ↔
      (digit < 10 ∧ (base < (2 ^ 64 - 1) / 10 ∨
        (base = (2 ^ 64 - 1) / 10 ∧ digit ≤ 5))) := by
  constructor
  · rintro ⟨hd, hFit⟩
    refine ⟨hd, ?_⟩
    cases Nat.lt_or_ge base ((2 ^ 64 - 1) / 10) with
    | inl hLt => exact Or.inl hLt
    | inr hGe => exact Or.inr ⟨by omega, by omega⟩
  · rintro ⟨hd, hBase⟩
    refine ⟨hd, ?_⟩
    rcases hBase with hLt | ⟨hEq, hLe⟩
    · omega
    · omega

/-- Tree entry length reserves space and NUL delimiters before adding fixed
and name lengths, and every valid length is at least 2 (disjoint from 0). -/
theorem tree_entry_len_exact (fixed name : Nat) :
    (fixed + 1 + name + 1 < 2 ^ 64 ↔
      fixed ≤ 2 ^ 64 - 3 ∧ name ≤ 2 ^ 64 - 3 - fixed) ∧
    2 ≤ fixed + 1 + name + 1 := by
  refine ⟨⟨fun h => ⟨by omega, by omega⟩, fun ⟨h1, h2⟩ => by omega⟩, by omega⟩

/-- A positive pack delta distance reaching at or after the 12-byte header
yields a strictly earlier position that reconstructs the entry offset without
wrapping. -/
theorem pack_delta_base_exact (offset distance : Nat) :
    0 < distance ∧ 12 + distance ≤ offset →
      (offset - distance) + distance = offset ∧
      12 ≤ offset - distance ∧
      offset - distance < offset := by
  rintro ⟨h1, h2⟩
  exact ⟨by omega, by omega, by omega⟩

/-- Split commit-graph helpers: layer end guard below the no-parent sentinel,
level clamping, inline vs GDO2 offset selection, direct parent cutoff, and
index-bit masking. -/
theorem commit_graph_split_helpers (base rows level ceiling encoded overflow : Nat) :
    (base + rows < 1879048192 ↔ base ≤ 1879048191 ∧ rows ≤ 1879048191 - base) ∧
    (min level ceiling ≤ level ∧ min level ceiling ≤ ceiling) ∧
    ((if encoded < 2147483648 then encoded else overflow) = encoded ↔
      encoded < 2147483648 ∨ encoded = overflow) ∧
    (∀ b : Fin 256,
      (b.val < 112 → b.val ≠ 112 ∧ b.val < 128) ∧
      (b.val % 128 < 128 ∧ (b.val % 128).testBit 7 = false)) := by
  refine ⟨⟨fun h => ⟨by omega, by omega⟩, fun ⟨h1, h2⟩ => by omega⟩,
    ⟨Nat.min_le_left _ _, Nat.min_le_right _ _⟩, ?_, ?_⟩
  · cases Nat.lt_or_ge encoded 2147483648 with
    | inl h => simp [h]
    | inr h =>
      have hNot : ¬ encoded < 2147483648 := by omega
      simp [hNot, eq_comm]
  · decide +kernel

def hexChar (d : Nat) : Nat :=
  if d < 10 then 48 + d else 87 + d

/-- Lowercase hex encoding of every byte round-trips through lowercase hex
decoding. -/
theorem oid_hex_byte_roundtrip : ∀ b : Fin 256,
    let hi := lowerHexValue (hexChar (b.val / 16))
    let lo := lowerHexValue (hexChar (b.val % 16))
    hi < 16 ∧ lo < 16 ∧ hi * 16 + lo = b.val := by decide +kernel

def foldAscii (b : Nat) : Nat :=
  if 65 ≤ b ∧ b ≤ 90 then b + 32 else b

/-- ASCII case folding is idempotent, maps uppercase capitals to lowercase,
and leaves all other bytes unchanged. -/
theorem path_fold_ascii_idempotent : ∀ b : Fin 256,
    foldAscii (foldAscii b.val) = foldAscii b.val ∧
    (65 ≤ b.val ∧ b.val ≤ 90 → 97 ≤ foldAscii b.val ∧ foldAscii b.val ≤ 122) ∧
    (¬(65 ≤ b.val ∧ b.val ≤ 90) → foldAscii b.val = b.val) := by decide +kernel

/-- Refname forbidden bytes are exactly ASCII controls, space, DEL, and the
seven Git punctuation characters; all non-ASCII bytes are permitted. -/
theorem refname_forbidden_byte_exact : ∀ b : Fin 256,
    ((b.val < 33 ∨ b.val ∈ [42, 58, 63, 91, 92, 94, 126, 127]) ↔
      (b.val ≤ 31 ∨ b.val = 32 ∨ b.val = 127 ∨ b.val ∈ [42, 58, 63, 91, 92, 94, 126])) ∧
    (128 ≤ b.val → ¬(b.val < 33 ∨ b.val ∈ [42, 58, 63, 91, 92, 94, 126, 127])) := by
  decide +kernel

/-- Every reftable varint byte splits cleanly into its high continuation bit
and low 7-bit digit. -/
theorem reftable_varint_byte_split : ∀ b : Fin 256,
    b.val = (if 128 ≤ b.val then 128 else 0) + b.val % 128 ∧
    b.val % 128 < 128 ∧
    (b.val.testBit 7 = true ↔ 128 ≤ b.val) := by decide +kernel

/-- Bit 7 terminates an extra-parent edge word in commit-graph EDGE chunks. -/
theorem commit_graph_last_edge_bit : ∀ b : Fin 256,
    b.val.testBit 7 = true ↔ 128 ≤ b.val := by decide +kernel

def mergeChoice (m : Nat) : Nat :=
  if (m % 8) ∈ [1, 3, 4, 5, 7] then 0
  else if (m % 8) ∈ [2, 6] then 1 else 2

/-- The three-way relation mask selects ours when sides agree or incoming is
unchanged, theirs when current is unchanged and incoming changed, and
divergent handling only when all three bits are clear. -/
theorem merge_select_entry_table : ∀ m : Fin 256,
    (mergeChoice m.val = 0 ↔
      m.val % 2 = 1 ∨ (m.val % 2 = 0 ∧ (m.val / 2) % 2 = 0 ∧ (m.val / 4) % 2 = 1)) ∧
    (mergeChoice m.val = 1 ↔ m.val % 2 = 0 ∧ (m.val / 2) % 2 = 1) ∧
    (mergeChoice m.val = 2 ↔ m.val % 8 = 0) := by decide +kernel

/-- NUL is the sole byte that classifies a blob prefix as binary. -/
theorem merge_binary_byte_nul : ∀ b : Fin 256,
    (b.val == 0) = true ↔ b.val = 0 := by decide +kernel

/-- Only byte 1 is accepted as the low byte of the SSHSIG version field. -/
theorem sshsig_version_one : ∀ b : Fin 256,
    (b.val == 1) = true ↔ b.val = 1 := by decide +kernel

/-- A single base64 padding character requires the two low bits of the
preceding sextet to be clear. -/
theorem sshsig_single_padding : ∀ sextet : Fin 64,
    sextet.val % 4 = 0 ↔
      sextet.val.testBit 0 = false ∧ sextet.val.testBit 1 = false := by decide +kernel

def pktHexValue (b : Nat) : Nat :=
  if 48 ≤ b ∧ b ≤ 57 then b - 48 else
  if 65 ≤ b ∧ b ≤ 70 then b - 55 else
  if 97 ≤ b ∧ b ≤ 102 then b - 87 else 255

/-- Pkt-line hex decoding accepts decimal and both ASCII hex cases
consistently with ASCII folding and maps all other bytes to 255. -/
theorem pktline_hex_digit_roundtrip : ∀ b : Fin 256,
    (pktHexValue b.val < 16 ↔
      (48 ≤ b.val ∧ b.val ≤ 57) ∨ (65 ≤ b.val ∧ b.val ≤ 70) ∨ (97 ≤ b.val ∧ b.val ≤ 102)) ∧
    pktHexValue b.val = pktHexValue (foldAscii b.val) ∧
    (16 ≤ pktHexValue b.val → pktHexValue b.val = 255) := by decide +kernel

/-- Allowed transport URL bytes are visible ASCII excluding backslash. -/
theorem transport_url_byte_exact : ∀ b : Fin 256,
    (32 < b.val ∧ b.val < 127 ∧ b.val ≠ 92) ↔
      (33 ≤ b.val ∧ b.val ≤ 126 ∧ b.val ≠ 92) := by decide +kernel

/-- SSH destination atom bytes are ASCII alphanumerics, hyphen, dot and
underscore, forming a subset of safe visible URL bytes without apostrophes. -/
theorem ssh_name_byte_exact : ∀ b : Fin 256,
    (b.val ∈ [45, 46, 95] ∨ (48 ≤ b.val ∧ b.val ≤ 57) ∨
      (65 ≤ b.val ∧ b.val ≤ 90) ∨ (97 ≤ b.val ∧ b.val ≤ 122)) →
      (33 ≤ b.val ∧ b.val ≤ 126 ∧ b.val ≠ 92 ∧ b.val ≠ 39) := by decide +kernel

/-- Only ASCII hyphen (45) is refused as the leading byte of an SSH atom or
repository path. -/
theorem ssh_first_byte_no_hyphen : ∀ b : Fin 256,
    (b.val != 45) = true ↔ b.val ≠ 45 := by decide +kernel

/-- SSH repository paths exclude ASCII control characters and DEL while
preserving space and non-ASCII bytes. -/
theorem ssh_path_byte_exact : ∀ b : Fin 256,
    (32 ≤ b.val ∧ b.val ≠ 127) ↔ ¬(b.val ≤ 31 ∨ b.val = 127) := by decide +kernel

/-- Only apostrophe (39) needs escaping inside a POSIX single-quoted word. -/
theorem ssh_quote_byte_apostrophe : ∀ b : Fin 256,
    (b.val == 39) = true ↔ b.val = 39 := by decide +kernel

/-- Protocol v2 capability names allow ASCII letters, digits, hyphen and
underscore, and are closed under ASCII case folding. -/
theorem transport_capability_key_exact : ∀ b : Fin 256,
    let ok := fun n => (65 ≤ n ∧ n ≤ 90) ∨ (97 ≤ n ∧ n ≤ 122) ∨
      (48 ≤ n ∧ n ≤ 57) ∨ n = 45 ∨ n = 95
    (ok b.val ↔ ok (foldAscii b.val)) ∧ (ok b.val → 33 ≤ b.val ∧ b.val ≤ 126) := by
  decide +kernel

/-- Server and push options preserve every byte except NUL and line feed. -/
theorem transport_server_option_exact : ∀ b : Fin 256,
    (b.val ≠ 0 ∧ b.val ≠ 10) ↔ b.val ∉ [0, 10] := by decide +kernel

/-- Shallow exclusion tokens forbid ASCII controls, space, and DEL while
preserving non-ASCII bytes. -/
theorem transport_shallow_revision_exact : ∀ b : Fin 256,
    (32 < b.val ∧ b.val ≠ 127) ↔ ¬(b.val ≤ 32 ∨ b.val = 127) := by decide +kernel

end RgitSpec.AnnealBytes
