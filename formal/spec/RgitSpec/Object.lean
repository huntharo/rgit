import Std

namespace RgitSpec.Object

abbrev Bytes := List UInt8

inductive Kind where
  | blob | tree | commit | tag
  deriving DecidableEq, Repr

def Kind.bytes : Kind → Bytes
  | .blob => [98, 108, 111, 98] -- blob
  | .tree => [116, 114, 101, 101] -- tree
  | .commit => [99, 111, 109, 109, 105, 116] -- commit
  | .tag => [116, 97, 103] -- tag

private def digit (n : Nat) : UInt8 := UInt8.ofNat (48 + n % 10)

/-- Canonical ASCII decimal, including a single zero for an empty payload. -/
def decimal (n : Nat) : Bytes :=
  if n < 10 then [digit n] else decimal (n / 10) ++ [digit n]
termination_by n

private theorem digit_ne_zero (n : Nat) : digit n ≠ 0 := by
  intro h
  have hn := congrArg UInt8.toNat h
  simp [digit, UInt8.toNat_ofNat] at hn
  omega

private theorem decimal_no_nul (n : Nat) : 0 ∉ decimal n := by
  unfold decimal
  split
  · simp [Ne.symm (digit_ne_zero n)]
  · simp [Ne.symm (digit_ne_zero n), decimal_no_nul (n / 10)]
termination_by n

def frame (kind : Kind) (payload : Bytes) : Bytes :=
  kind.bytes ++ [32] ++ decimal payload.length ++ [0] ++ payload

private def afterNul : Bytes → Bytes
  | [] => []
  | b :: rest => if b = 0 then rest else afterNul rest

private theorem afterNul_header (header payload : Bytes) (h : 0 ∉ header) :
    afterNul (header ++ [0] ++ payload) = payload := by
  induction header with
  | nil => simp [afterNul]
  | cons b rest ih =>
    simp only [List.mem_cons, not_or] at h
    simpa [afterNul, Ne.symm h.1] using ih h.2

private theorem header_no_nul (kind : Kind) (size : Nat) :
    0 ∉ kind.bytes ++ [32] ++ decimal size := by
  have h : 0 ∉ kind.bytes := by cases kind <;> decide
  simpa [decimal_no_nul] using h

theorem framing_injective {k₁ k₂ : Kind} {p₁ p₂ : Bytes}
    (h : frame k₁ p₁ = frame k₂ p₂) : k₁ = k₂ ∧ p₁ = p₂ := by
  have hp : p₁ = p₂ := by
    simpa only [frame, afterNul_header _ _ (header_no_nul _ _)] using congrArg afterNul h
  subst p₂
  have hk := congrArg (List.take 2) h
  cases k₁ <;> cases k₂ <;> first | exact ⟨rfl, rfl⟩ | simp [frame, Kind.bytes] at hk

inductive HashFormat where
  | sha1 | sha256
  deriving DecidableEq

def HashFormat.length : HashFormat → Nat
  | .sha1 => 20
  | .sha256 => 32

abbrev Oid (format : HashFormat) := {bytes : Bytes // bytes.length = format.length}

structure GitObject where
  kind : Kind
  payload : Bytes

/-- Hashing is supplied by the hash implementation. Framing injectivity makes no
claim about collisions of the hash itself. -/
def address {format : HashFormat} (hash : Bytes → Oid format) (object : GitObject) :
    Oid format := hash (frame object.kind object.payload)

/-- Edges are decoded dependencies, such as commit-to-tree or tag-to-target.
Gitlinks are external and do not give an edge in the local store. -/
inductive Reachable (edge : α → α → Prop) (root : α) : α → Prop where
  | root : Reachable edge root root
  | follow : Reachable edge root source → edge source target → Reachable edge root target

def Closed (edge : α → α → Prop) (present : α → Prop) : Prop :=
  ∀ ⦃source target⦄, present source → edge source target → present target

theorem reachability_closed {edge : α → α → Prop} {present : α → Prop}
    (closed : Closed edge present) (start : present root)
    (path : Reachable edge root target) : present target := by
  induction path with
  | root => exact start
  | follow _ link ih => exact closed ih link

/-- Every object reachable from any published name exists in durable storage. -/
def ObjectsBeforeNames (edge : α → α → Prop) (durable : α → Prop) (names : List α) : Prop :=
  ∀ ⦃root target⦄, root ∈ names → Reachable edge root target → durable target

theorem publish_from_closed_store {edge : α → α → Prop} {durable : α → Prop}
    (closed : Closed edge durable) (roots : ∀ root ∈ names, durable root) :
    ObjectsBeforeNames edge durable names :=
  fun {_ _} mem path => reachability_closed closed (roots _ mem) path

theorem durable_growth {edge : α → α → Prop} {before after : α → Prop}
    (growth : ∀ object, before object → after object)
    (safe : ObjectsBeforeNames edge before names) : ObjectsBeforeNames edge after names :=
  fun {_ _} mem path => growth _ (safe mem path)

end RgitSpec.Object
