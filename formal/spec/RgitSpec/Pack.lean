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

/-- Snapshot facts are supplied by the native boundary. A generation is a
file identity, modification time and complete payload. -/
structure Pin where
  fileId : Nat
  mtime : Nat
  bytes : List UInt8

structure Recovery where
  original : Pin
  current : Pin
  localTransport : Prop
  dead : Prop
  cutoff : Option Nat
  permitted : Prop
  locked : Prop
  published : Prop
  source : Nat → Prop
  finalPack : Nat → Prop
  contains : Nat → Nat → Prop
  old : Nat

variable (s : Recovery)

/-- Coverage is restricted to the final local inventory. The old identity
may occur there only if reused, in which case it must never be retired. -/
def ready : Prop :=
  s.permitted ∧ s.localTransport ∧ s.dead ∧
  (∃ t, s.cutoff = some t ∧ s.original.mtime < t) ∧
  s.locked ∧ s.current = s.original ∧ s.published ∧
  ∀ o, s.source o → ∃ p, s.finalPack p ∧ s.contains p o

inductive RecoveryCut where
  | pinned
  | unpinned (checked : ready s)
  | indexGone (checked : ready s) (obsolete : ¬ s.finalPack s.old)
  | packGone (checked : ready s) (obsolete : ¬ s.finalPack s.old)

def pinPresent : RecoveryCut s → Prop
  | .pinned => True
  | _ => False

def indexed (p : Nat) : RecoveryCut s → Prop
  | .indexGone .. | .packGone .. => p ≠ s.old
  | _ => True

theorem release_requires_cas (c : RecoveryCut s) (h : ¬ pinPresent s c) :
    s.localTransport ∧ s.dead ∧ s.locked ∧ s.current = s.original ∧ s.published ∧
    (∃ t, s.cutoff = some t ∧ s.original.mtime < t) := by
  have ok : ready s := by
    cases c with
    | pinned => exact False.elim (h trivial)
    | unpinned check | indexGone check _ | packGone check _ => exact check
  obtain ⟨_, localNote, dead, age, lock, cas, published, _⟩ := ok
  exact ⟨localNote, dead, lock, cas, published, age⟩

theorem recovery_lossless (c : RecoveryCut s) (o : Nat) (src : s.source o) :
    indexed s s.old c ∨
    (¬ pinPresent s c ∧ s.published ∧
      ∃ p, s.finalPack p ∧ indexed s p c ∧ s.contains p o) := by
  cases c with
  | pinned | unpinned _ => exact Or.inl trivial
  | indexGone ok obsolete | packGone ok obsolete =>
    obtain ⟨_, _, _, _, _, _, published, coverage⟩ := ok
    obtain ⟨p, survivor, member⟩ := coverage o src
    have different : p ≠ s.old := fun eq => obsolete (eq ▸ survivor)
    exact Or.inr ⟨id, published, p, survivor, different, member⟩

end Repack

namespace Forest

/-- An edge points from base to target. Ranks are supplied by the validator's
computed depths, or by Stage 4's canonical ordering. -/
inductive Path (edge : Nat → Nat → Prop) : Nat → Nat → Prop where
  | single : edge a b → Path edge a b
  | next : Path edge a b → edge b c → Path edge a c

theorem path_increases {edge : Nat → Nat → Prop} {rank : Nat → Nat}
    (ordered : ∀ a b, edge a b → rank a < rank b)
    {a b : Nat} (p : Path edge a b) : rank a < rank b := by
  induction p with
  | single e => exact ordered _ _ e
  | next _ e ih => exact Nat.lt_trans ih (ordered _ _ e)

theorem ordered_acyclic {edge : Nat → Nat → Prop} {rank : Nat → Nat}
    (ordered : ∀ a b, edge a b → rank a < rank b) (a : Nat) :
    ¬ Path edge a a := by
  intro p
  exact Nat.lt_irrefl _ (path_increases ordered p)

/-- Validation checks exact successor depths and both role and global caps.
Finite array membership and computing these depths are Rust oracle obligations. -/
def valid (edge : Nat → Nat → Prop) (depth cap : Nat → Nat) (limit : Nat) : Prop :=
  (∀ a b, edge a b → depth b = depth a + 1) ∧
  (∀ a, depth a ≤ cap a ∧ depth a ≤ limit)

theorem validation_sound {edge : Nat → Nat → Prop} {depth cap : Nat → Nat}
    {limit : Nat} (h : valid edge depth cap limit) :
    (∀ a, ¬ Path edge a a) ∧ (∀ a, depth a ≤ cap a ∧ depth a ≤ limit) := by
  refine ⟨?_, h.2⟩
  intro a
  apply ordered_acyclic (rank := depth) _ a
  intro x y e
  have := h.1 x y e
  omega

/-- Append one forward canonical edge; existing edges need only the same rank. -/
def attach (edge : Nat → Nat → Prop) (base child : Nat) (a b : Nat) : Prop :=
  edge a b ∨ (a = base ∧ b = child)

theorem attachment_acyclic {edge : Nat → Nat → Prop} {rank : Nat → Nat}
    {base child : Nat} (ordered : ∀ a b, edge a b → rank a < rank b)
    (forward : rank base < rank child) (a : Nat) :
    ¬ Path (attach edge base child) a a := by
  apply ordered_acyclic (rank := rank) _ a
  intro x y e
  rcases e with old | ⟨rfl, rfl⟩
  · exact ordered x y old
  · exact forward

/-- Exact natural-number version of the two checked u8 additions and caps. -/
def crossPathSlack (parent height rootCap limit : Nat) : Option Nat :=
  let next := parent + 1
  if next + height ≤ limit ∧ next ≤ rootCap ∧ next + height < 256
  then some next else none

theorem slack_sound {parent height rootCap limit next : Nat}
    (accepted : crossPathSlack parent height rootCap limit = some next) :
    next = parent + 1 ∧ next + height ≤ limit ∧ next ≤ rootCap ∧
      next < 256 ∧ next + height < 256 := by
  simp only [crossPathSlack] at accepted
  split at accepted
  · cases accepted
    omega
  · contradiction

/-- max_root_depth is a lower bound on each descendant's residual role cap.
The input subtree must already be valid; saturated subtraction alone cannot
certify an invalid subtree with a zero residual. -/
theorem descendant_caps {parent height rootCap limit next distance cap : Nat}
    (accepted : crossPathSlack parent height rootCap limit = some next)
    (inSubtree : distance ≤ height) (residual : rootCap + distance ≤ cap) :
    next + distance ≤ cap ∧ next + distance ≤ limit := by
  have := slack_sound accepted
  omega

/-- A DFS/Kahn emission certificate numbers each base strictly before its child.
The theorem extends the direct-edge contract to every transitive descendant. -/
theorem emission_order {edge : Nat → Nat → Prop} {pos : Nat → Nat}
    (before : ∀ a b, edge a b → pos a < pos b) {a b : Nat}
    (p : Path edge a b) : pos a < pos b := path_increases before p

end Forest

namespace Delta

def copySize (raw : Nat) : Nat := if raw = 0 then 65536 else raw

def copySpan (offset raw baseLen : Nat) : Bool :=
  decide (offset + copySize raw ≤ baseLen)

theorem shorthand : copySize 0 = 65536 := rfl

theorem copy_span_sound {offset raw baseLen : Nat}
    (h : copySpan offset raw baseLen = true) :
    offset ≤ baseLen ∧ copySize raw ≤ baseLen - offset := by
  simp only [copySpan, decide_eq_true_eq] at h
  omega

def insertOpcode (cmd : Nat) : Bool := decide (1 ≤ cmd ∧ cmd ≤ 127)

theorem insert_framing {cmd : Nat} (h : insertOpcode cmd = true) :
    cmd ≠ 0 ∧ cmd < 128 := by
  simp only [insertOpcode, decide_eq_true_eq] at h
  omega

/-- One little-endian seven-bit header digit. The loop maintains the low-bit
prefix bound; this makes addition equivalent to Rust's bitwise OR. -/
def headerStep (low raw shift : Nat) : Option Nat :=
  let placed := raw % 128 * 2^shift
  if shift < 64 ∧ low < 2^shift ∧ low + placed < 2^64
  then some (low + placed) else none

theorem header_step_sound {low raw shift next : Nat}
    (h : headerStep low raw shift = some next) :
    shift < 64 ∧ next < 2^64 ∧ next = low + raw % 128 * 2^shift := by
  simp only [headerStep] at h
  split at h
  · cases h
    exact ⟨by omega, by omega, rfl⟩
  · contradiction

/-- Copy operand slots are ordered least-significant byte first. An unset
flag consumes no byte but still advances the positional weight. Rust supplies
four offset flags or three size flags from the command byte. -/
def readCopyOperand : List Bool → List UInt8 → Option (Nat × List UInt8)
  | [], bytes => some (0, bytes)
  | false :: flags, bytes => do
    let (value, tail) ← readCopyOperand flags bytes
    pure (256 * value, tail)
  | true :: _, [] => none
  | true :: flags, byte :: bytes => do
    let (value, tail) ← readCopyOperand flags bytes
    pure (byte.toNat + 256 * value, tail)

theorem operand_framing {flags : List Bool} {bytes tail : List UInt8} {value : Nat}
    (h : readCopyOperand flags bytes = some (value, tail)) :
    bytes.length = tail.length + (flags.filter id).length := by
  induction flags generalizing bytes value tail with
  | nil =>
    simp only [readCopyOperand, Option.some.injEq, Prod.mk.injEq] at h
    rcases h with ⟨_, rfl⟩
    simp
  | cons flag flags ih =>
    cases flag
    · cases hr : readCopyOperand flags bytes with
      | none => simp [readCopyOperand, hr] at h
      | some pair =>
        rcases pair with ⟨v, rest⟩
        have size := ih hr
        simp [readCopyOperand, hr] at h
        rcases h with ⟨_, rfl⟩
        simpa using size
    · cases bytes with
      | nil => simp [readCopyOperand] at h
      | cons byte bytes =>
        cases hr : readCopyOperand flags bytes with
        | none => simp [readCopyOperand, hr] at h
        | some pair =>
          rcases pair with ⟨v, rest⟩
          have size := ih hr
          simp [readCopyOperand, hr] at h
          rcases h with ⟨_, rfl⟩
          simpa [Nat.add_assoc, Nat.add_comm, Nat.add_left_comm] using congrArg Nat.succ size

theorem operand_truncated {flags : List Bool} {bytes : List UInt8}
    (short : bytes.length < (flags.filter id).length) :
    readCopyOperand flags bytes = none := by
  cases h : readCopyOperand flags bytes with
  | none => rfl
  | some pair =>
    have := operand_framing h
    omega

/-- Decoded instructions retain copy offsets and literal bytes. -/
inductive Instruction where
  | copy (offset raw : Nat)
  | insert (bytes : List UInt8)

def chunk (base : List UInt8) : Instruction → Option (List UInt8)
  | .copy offset raw =>
    if copySpan offset raw base.length then
      some ((base.drop offset).take (copySize raw)) else none
  | .insert bytes =>
    if insertOpcode bytes.length then some bytes else none

def run (base : List UInt8) : List Instruction → Option (List UInt8)
  | [] => some []
  | i :: rest => do
    let part ← chunk base i
    let tail ← run base rest
    pure (part ++ tail)

def applyBounded (base : List UInt8) (source target bound : Nat)
    (instructions : List Instruction) : Option (List UInt8) := do
  if source ≠ base.length ∨ target > bound then none else do
    let result ← run base instructions
    if result.length = target then some result else none

theorem apply_exact {base result : List UInt8} {source target bound : Nat}
    {instructions : List Instruction}
    (h : applyBounded base source target bound instructions = some result) :
    source = base.length ∧ result.length = target ∧ result.length ≤ bound := by
  simp only [applyBounded] at h
  split at h
  · contradiction
  · rename_i safe
    cases hr : run base instructions with
    | none => simp [hr] at h
    | some out =>
      simp only [hr] at h
      change (if out.length = target then some out else none) = some result at h
      split at h
      · cases h
        omega
      · contradiction

/-- Framing obligations for every instruction, independent of output equality. -/
def framed (baseLen : Nat) : Instruction → Prop
  | .copy offset raw => offset + copySize raw ≤ baseLen
  | .insert bytes => 1 ≤ bytes.length ∧ bytes.length ≤ 127

theorem chunk_framing {base part : List UInt8} {i : Instruction}
    (h : chunk base i = some part) : framed base.length i := by
  cases i with
  | copy offset raw =>
    simp only [chunk] at h
    split at h
    · rename_i fit
      simpa only [framed, copySpan, decide_eq_true_eq] using fit
    · contradiction
  | insert bytes =>
    simp only [chunk] at h
    split at h
    · rename_i fit
      simpa only [framed, insertOpcode, decide_eq_true_eq] using fit
    · contradiction

theorem copy_chunk_length {base part : List UInt8} {offset raw : Nat}
    (h : chunk base (.copy offset raw) = some part) : part.length = copySize raw := by
  simp only [chunk] at h
  split at h
  · rename_i fit
    cases h
    have bound := (copy_span_sound fit).2
    simp only [List.length_take, List.length_drop, Nat.min_eq_left bound]
  · contradiction

theorem run_framing {base result : List UInt8} {instructions : List Instruction}
    (h : run base instructions = some result) :
    ∀ i ∈ instructions, framed base.length i := by
  induction instructions generalizing result with
  | nil => simp
  | cons head rest ih =>
    cases hc : chunk base head with
    | none => simp [run, hc] at h
    | some part =>
      cases ht : run base rest with
      | none => simp [run, hc, ht] at h
      | some tail =>
        intro i member
        rcases List.mem_cons.mp member with eq | member
        · subst i
          exact chunk_framing hc
        · exact ih ht i member

/-- Successful application entails both exact bounded output and safe framing
of every copy/insert, rather than merely a matching output length. -/
theorem apply_framing {base result : List UInt8} {source target bound : Nat}
    {instructions : List Instruction}
    (h : applyBounded base source target bound instructions = some result) :
    ∀ i ∈ instructions, framed base.length i := by
  simp only [applyBounded] at h
  split at h
  · contradiction
  · cases hr : run base instructions with
    | none => simp [hr] at h
    | some out => exact run_framing hr

end Delta

end RgitSpec.Pack
