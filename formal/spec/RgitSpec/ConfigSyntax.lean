import Std

namespace RgitSpec.ConfigSyntax

def alphanumeric (byte : Nat) : Prop :=
  (48 ≤ byte ∧ byte ≤ 57) ∨ (65 ≤ byte ∧ byte ≤ 90) ∨ (97 ≤ byte ∧ byte ≤ 122)

def keyFirstByte (byte : Nat) : Prop :=
  (65 ≤ byte ∧ byte ≤ 90) ∨ (97 ≤ byte ∧ byte ≤ 122)

def keyNameByte (byte : Nat) : Prop :=
  alphanumeric byte ∨ byte = 45

def sectionNameByte (byte : Nat) : Prop :=
  alphanumeric byte ∨ byte = 45 ∨ byte = 46

/-- Every admitted first byte also continues a variable name. -/
theorem key_first_byte_continues_name {byte : Nat} (h : keyFirstByte byte) :
    keyNameByte byte := by
  unfold keyFirstByte at h
  unfold keyNameByte alphanumeric
  omega

/-- Variable-name bytes never close a header, assign a value or start a
comment or quoted subsection. -/
theorem key_name_byte_excludes_syntax {byte : Nat} (h : keyNameByte byte) :
    byte ≠ 93 ∧ byte ≠ 61 ∧ byte ≠ 35 ∧ byte ≠ 59 ∧ byte ≠ 34 ∧ byte ≠ 32 ∧ byte ≠ 46 := by
  unfold keyNameByte alphanumeric at h
  omega

/-- A section header name admits variable-name bytes and the subsection dot,
and nothing that ends the bracket or begins a quoted subsection. -/
theorem section_name_byte_extends_key {byte : Nat} :
    sectionNameByte byte ↔ keyNameByte byte ∨ byte = 46 := by
  unfold sectionNameByte keyNameByte
  exact or_assoc.symm

theorem section_name_byte_excludes_delimiters {byte : Nat} (h : sectionNameByte byte) :
    byte ≠ 93 ∧ byte ≠ 34 ∧ byte ≠ 32 ∧ byte ≠ 9 ∧ byte ≠ 10 := by
  unfold sectionNameByte alphanumeric at h
  omega

end RgitSpec.ConfigSyntax
