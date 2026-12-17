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

namespace Repack

/-- Packs and objects are named by content identity. External additions may
arrive at any cut. Writers respect publication locks and synced files persist.
The encoder supplies a destination for every selected object and the same
pack identity always denotes the same contents. -/
structure Plan where
  original : Nat → Prop
  keep : Nat → Bool
  loose : Nat → Prop
  contains : Nat → Nat → Prop
  destination : Nat → Nat

variable (r : Plan)

def selected (o : Nat) : Prop :=
  r.loose o ∨ ∃ p, r.original p ∧ ¬ r.keep p ∧ r.contains p o

def generated (p : Nat) : Prop :=
  ∃ o, selected r o ∧ r.destination o = p

def survivors (p : Nat) : Prop :=
  generated r p ∨ (r.original p ∧ r.keep p)

def obsolete (p : Nat) : Prop :=
  r.original p ∧ ¬ r.keep p ∧ ¬ generated r p

/-- Prefixes of the durable publication order. The last two phases
allow an arbitrary subset of unlinks to have completed. -/
inductive Cut where
  | initial
  | publish_packs
  | publish_midx
  | publish_bitmap
  | prune_loose (removed : Nat → Prop)
  | delete_obsolete_packs (removed : Nat → Prop)

def packsPublished : Cut → Prop
  | .initial => False
  | _ => True

def midxPublished : Cut → Prop
  | .initial | .publish_packs => False
  | _ => True

def bitmapPublished : Cut → Prop
  | .publish_bitmap | .prune_loose _ | .delete_obsolete_packs _ => True
  | _ => False

def pruned (o : Nat) : Cut → Prop
  | .prune_loose removed => r.loose o ∧ removed o
  | .delete_obsolete_packs _ => r.loose o
  | _ => False

def deleted (p : Nat) : Cut → Prop
  | .delete_obsolete_packs removed => obsolete r p ∧ removed p
  | _ => False

theorem cleanup_order (c : Cut) (o p : Nat)
    (h : pruned r o c ∨ deleted r p c) :
    packsPublished c ∧ midxPublished c ∧ bitmapPublished c := by
  cases c <;> simp_all [pruned, deleted, packsPublished, midxPublished, bitmapPublished]

theorem protected_pack (p : Nat) (c : Cut)
    (protectedId : generated r p ∨ ¬ r.original p) :
    ¬ obsolete r p ∧ ¬ deleted r p c := by
  have safe : ¬ obsolete r p := fun h =>
    protectedId.elim h.2.2 (fun external => external h.1)
  exact ⟨safe, by cases c <;> simp [deleted, safe]⟩

def available (external : Nat → Prop) (c : Cut) (o : Nat) : Prop :=
  (r.loose o ∧ ¬ pruned r o c) ∨
    ∃ p, (r.original p ∨ external p ∨ (packsPublished c ∧ generated r p)) ∧
      ¬ deleted r p c ∧ r.contains p o

/-- Initial coverage is required only for reachable objects. The stronger
conclusion covers every initial local object, including unreachable ones. -/
theorem crash_safety (external : Nat → Prop) (c : Cut) (o : Nat)
    (encoded : ∀ x, selected r x → r.contains (r.destination x) x)
    (initial : r.loose o ∨ ∃ p, r.original p ∧ r.contains p o) :
    available r external c o := by
  have replacement (s : selected r o) (h : packsPublished c) : available r external c o := by
    have g : generated r (r.destination o) := ⟨o, s, rfl⟩
    exact .inr ⟨_, .inr (.inr ⟨h, g⟩), (protected_pack r _ c (.inl g)).2, encoded _ s⟩
  rcases initial with loose | ⟨p, orig, member⟩
  · cases c with
    | initial => exact .inl ⟨loose, id⟩
    | _ => exact replacement (.inl loose) trivial
  · cases c with
    | delete_obsolete_packs removed =>
      by_cases keep : r.keep p
      · exact .inr ⟨p, .inl orig, fun d => d.1.2.1 keep, member⟩
      · exact replacement (.inr ⟨p, orig, keep, member⟩) trivial
    | _ => exact .inr ⟨p, .inl orig, id, member⟩

theorem loose_only (empty : ∀ p, ¬ r.original p) (input : ∃ o, r.loose o) :
    (∃ p, survivors r p) ∧ (∀ p, survivors r p ↔ generated r p) := by
  obtain ⟨o, loose⟩ := input
  exact ⟨⟨r.destination o, .inl ⟨o, .inl loose, rfl⟩⟩,
    fun p => ⟨fun h => h.elim id (fun kept => False.elim (empty p kept.1)), Or.inl⟩⟩

end Repack

end RgitSpec.Pack
