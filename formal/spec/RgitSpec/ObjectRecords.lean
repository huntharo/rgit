import Std

namespace RgitSpec.ObjectRecords

def sizeDigit (byte : Nat) : Prop := 48 ≤ byte ∧ byte ≤ 57

def identityForbidden (byte : Nat) : Prop :=
  byte = 0 ∨ byte = 10 ∨ byte = 60 ∨ byte = 62

def reflogMessageByte (byte : Nat) : Prop :=
  byte ≠ 0 ∧ byte ≠ 9 ∧ byte ≠ 10 ∧ byte ≠ 13 ∧ byte ≠ 32

/-- Size digits never coincide with the header's space separator or NUL
terminator, so the size field ends unambiguously. -/
theorem size_digit_excludes_header_delimiters {byte : Nat} (h : sizeDigit byte) :
    byte ≠ 0 ∧ byte ≠ 32 := by
  unfold sizeDigit at h
  omega

/-- An admitted identity byte cannot open or close the email field or end the
header line. -/
theorem identity_admitted_bytes_keep_one_field {byte : Nat} (h : ¬ identityForbidden byte) :
    byte ≠ 60 ∧ byte ≠ 62 ∧ byte ≠ 10 ∧ byte ≠ 0 := by
  unfold identityForbidden at h
  omega

/-- A verbatim reflog message byte cannot end the record or split its
tab-separated message field. -/
theorem reflog_message_byte_is_single_line {byte : Nat} (h : reflogMessageByte byte) :
    byte ≠ 10 ∧ byte ≠ 13 ∧ byte ≠ 9 ∧ byte ≠ 0 := by
  unfold reflogMessageByte at h
  omega

/-- Identity-forbidden line feed and NUL are also excluded from reflog
messages, so a reflog line has exactly one terminator. -/
theorem identity_terminators_not_reflog_bytes {byte : Nat}
    (h : byte = 0 ∨ byte = 10) : identityForbidden byte ∧ ¬ reflogMessageByte byte := by
  unfold identityForbidden reflogMessageByte
  omega

end RgitSpec.ObjectRecords
