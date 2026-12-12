import Std

namespace RgitSpec.PathSafety

abbrev Component := List UInt8
abbrev Path := List Component

def asciiLower (b : UInt8) : UInt8 :=
  if 65 ≤ b ∧ b ≤ 90 then b + 32 else b

def trimWindowsSuffix (c : Component) : Component :=
  (c.reverse.dropWhile (fun b => b == 46 || b == 32)).reverse

private def hfsIgnorable (a b c : UInt8) : Bool :=
  (a == 0xe2 &&
    ((b == 0x80 && ((0x8c ≤ c && c ≤ 0x8f) || (0xaa ≤ c && c ≤ 0xae))) ||
     (b == 0x81 && (0xaa ≤ c && c ≤ 0xaf)))) ||
  (a == 0xef && b == 0xbb && c == 0xbf)

/-- Remove the UTF-8 encodings of U+200C–200F, U+202A–202E, U+206A–206F
and U+FEFF. Other bytes pass through unchanged, including non-UTF-8 names. -/
def stripHfsIgnorables : Component → Component
  | a :: b :: c :: rest =>
    if hfsIgnorable a b c then stripHfsIgnorables rest
    else a :: stripHfsIgnorables (b :: c :: rest)
  | rest => rest

def dotGit : Component := [46, 103, 105, 116]
def shortGit : Component := [103, 105, 116, 126, 49]

def WindowsAlias (c : Component) : Prop :=
  let folded := (trimWindowsSuffix c).map asciiLower
  folded = dotGit ∨ folded = shortGit

def HfsAlias (c : Component) : Prop :=
  let folded := (stripHfsIgnorables c).map asciiLower
  folded = dotGit ∨ folded = shortGit

/-- Components are already split at slash. The colon guard also excludes
Windows alternate data streams. Trailing dots/spaces must not hide a traversal
component or a spelling of the repository metadata directory. -/
def SafeComponent (c : Component) : Prop :=
  c ≠ [] ∧ c.getLast? ≠ some 46 ∧ c.getLast? ≠ some 32 ∧
  stripHfsIgnorables c ∉ [[], [46], [46, 46]] ∧
  0 ∉ c ∧ 47 ∉ c ∧ 92 ∉ c ∧ 58 ∉ c ∧ ¬ WindowsAlias c ∧ ¬ HfsAlias c

instance (c : Component) : Decidable (SafeComponent c) := by
  unfold SafeComponent WindowsAlias HfsAlias
  infer_instance

def SafePath (path : Path) : Prop :=
  path ≠ [] ∧ path.all (fun c => decide (SafeComponent c)) = true

instance (path : Path) : Decidable (SafePath path) := by
  unfold SafePath
  infer_instance

def checkPath (path : Path) : Bool := decide (SafePath path)

theorem check_path_iff {path : Path} :
    checkPath path = true ↔ path ≠ [] ∧ ∀ c ∈ path, SafeComponent c := by
  simp [checkPath, SafePath, List.all_eq_true]

theorem reject_metadata_alias {path : Path} {c : Component} (member : c ∈ path)
    (alias : WindowsAlias c ∨ HfsAlias c) : checkPath path = false := by
  apply Bool.eq_false_iff.2
  intro accepted
  have safe := (check_path_iff.mp accepted).2 c member
  unfold SafeComponent at safe
  grind

/-- Concrete spellings exercise the byte-level policy, including a raw byte
that is neither ASCII nor a valid standalone UTF-8 sequence. -/
theorem cross_platform_examples :
    checkPath [[]] = false ∧
    checkPath [[46]] = false ∧
    checkPath [[46, 46]] = false ∧
    checkPath [[97, 0, 98]] = false ∧
    checkPath [[97, 92, 98]] = false ∧
    checkPath [[46, 71, 73, 84, 46, 32]] = false ∧
    checkPath [[71, 73, 84, 126, 49]] = false ∧
    checkPath [[46, 71, 0xe2, 0x80, 0x8d, 73, 84]] = false ∧
    checkPath [[102, 111, 111, 46]] = false ∧
    checkPath [[102, 111, 111, 32]] = false ∧
    checkPath [[0xef, 0xbb, 0xbf]] = false ∧
    checkPath [[46, 46, 0xe2, 0x80, 0x8d]] = false ∧
    checkPath [[103, 105, 116, 126, 49, 0xef, 0xbb, 0xbf]] = false ∧
    checkPath [[255], [97]] = true := by
  decide

inductive NodeKind where
  | directory | symlink | other
  deriving DecidableEq

/-- `kindAt` describes observations relative to a held root. Every traversed
parent, including the root itself, must be observed as a directory. The leaf is
not traversed and may be a symlink to be recorded as a Git symlink entry. -/
def SafeDescent (kindAt : Path → NodeKind) (path : Path) : Prop :=
  SafePath path ∧
  ∀ parent child suffix, path = parent ++ child :: suffix → kindAt parent = .directory

theorem safe_descent_prefix {kindAt : Path → NodeKind} {front suffix : Path}
    (safe : SafeDescent kindAt (front ++ suffix)) (nonempty : front ≠ []) :
    SafeDescent kindAt front := by
  refine ⟨⟨nonempty, ?_⟩, ?_⟩
  · apply List.all_eq_true.mpr
    intro c member
    exact List.all_eq_true.mp safe.1.2 c (List.mem_append_left _ member)
  · intro parent child tail eq
    exact safe.2 parent child (tail ++ suffix) (by simp [eq])

theorem reject_symlink_parent {kindAt : Path → NodeKind} {parent : Path}
    (link : kindAt parent = .symlink) : ¬ SafeDescent kindAt (parent ++ child :: suffix) := by
  intro safe
  have observed := safe.2 parent child suffix rfl
  rw [link] at observed
  contradiction

end RgitSpec.PathSafety
