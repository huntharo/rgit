module
prelude
public import Trusted.MirSemantics

@[expose] public section

namespace Specs

open Trusted.MirAst Trusted.MirSemantics

def byte (n : Nat) : Val := .scalar ⟨.i8, false, BitVec.ofNat 128 n⟩

/-- Two reachability flags are present exactly when the residue mod four is three. -/
def bothTips (n : Nat) : Val := .bool (n % 4 == 3)

/-- The two positions of a byte in base 16 select digits from the lowercase alphabet. -/
def hex (n : Nat) : Val :=
  let alphabet := [48, 49, 50, 51, 52, 53, 54, 55, 56, 57, 97, 98, 99, 100, 101, 102]
  .array [byte (alphabet[n / 16]?.getD 0), byte (alphabet[n % 16]?.getD 0)]

/-- Pair each ASCII uppercase letter with its lowercase counterpart. -/
def lower (n : Nat) : Val :=
  byte (if 65 ≤ n ∧ n ≤ 90 then n + 32 else n)

/-- Git forbids the ASCII control characters, space and seven punctuation bytes. -/
def forbidden (n : Nat) : Val :=
  .bool (decide (n < 33) || [42, 58, 63, 91, 92, 94, 126, 127].contains n)

/-- The upper half of the byte alphabet carries the continuation flag. -/
def continuation (n : Nat) : Val := .bool (decide (128 ≤ n))

/-- A continuation and a terminal byte contribute the same base-128 digit
when they differ only in their most significant bit. -/
def base128Digit (n : Nat) : Val := byte (n % 128)

/-- The call reaches the specified return, and every terminal outcome equals it. -/
noncomputable def returns (p : Program) (q : Query) (value : Val) : Prop :=
  let outcome := TerminalOut.returned ⟨value, q.callerMem⟩
  BehaviorV2 p q outcome ∧ SatisfiesPostV2 p q (fun out => out = outcome)

/-- For every valid scalar input, return the specified value and leave caller memory intact. -/
noncomputable def returnsByteFunction (p : Program) (identity : String) (result : Nat → Val) : Prop :=
  ∃ (id : Nat) (body : Body),
    Trusted.MirSemantics.getElem? p.bodies id = some body ∧
    body.identity = identity ∧
    ∀ q : Query, ValidEntryArgsV2 body q →
      ∃ n : Nat, n < 256 ∧ q.args = [byte n] ∧
        returns (entryProgForBody p id) q (result n)

noncomputable def specs : SpecsV2 :=
  ⟨fun _ _ => True, fun p =>
    returnsByteFunction p "rust-path-v1::dag::reached_from_both" bothTips ∧
    returnsByteFunction p "rust-path-v1::oid::hex_byte" hex ∧
    returnsByteFunction p "rust-path-v1::path::fold_ascii" lower ∧
    returnsByteFunction p "rust-path-v1::refname::forbidden_byte" forbidden ∧
    returnsByteFunction p "rust-path-v1::reftable::varint_continues" continuation ∧
    returnsByteFunction p "rust-path-v1::reftable::varint_digit" base128Digit⟩

end Specs

end
