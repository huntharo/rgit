import Std

namespace RgitSpec.Merge

/-- A missing path is represented by none, just like a present file participates
in the equality comparisons against the base. -/
inductive Decision (α : Type) where
  | resolved (entry : Option α)
  | conflict (base ours theirs : Option α)
  deriving DecidableEq

def entry [DecidableEq α] (base ours theirs : Option α) : Decision α :=
  if ours = theirs then .resolved ours
  else if base = ours then .resolved theirs
  else if base = theirs then .resolved ours
  else .conflict base ours theirs

theorem entry_agreement [DecidableEq α] (base value : Option α) :
    entry base value value = .resolved value := by simp [entry]

theorem entry_ours_unchanged [DecidableEq α] (base theirs : Option α) :
    entry base base theirs = .resolved theirs := by
  by_cases h : base = theirs
  · subst theirs; simp [entry]
  · simp [entry, h]

theorem entry_theirs_unchanged [DecidableEq α] (base ours : Option α) :
    entry base ours base = .resolved ours := by
  by_cases h : ours = base
  · subst ours; simp [entry]
  · simp [entry, h, Ne.symm h]

theorem divergent_entries_preserve_inputs [DecidableEq α] (base ours theirs : Option α)
    (ho : ours ≠ base) (ht : theirs ≠ base) (hd : ours ≠ theirs) :
    entry base ours theirs = .conflict base ours theirs := by
  simp [entry, hd, Ne.symm ho, Ne.symm ht]

/-- Render two base-ordered regions whose edit spans do not overlap.
The unchanged gap, prefix and suffix may be empty. -/
def renderDisjoint (before left gap right after : List α) : List α :=
  (before ++ left) ++ (gap ++ (right ++ after))

theorem disjoint_preserves_gap (before left gap right after : List α) :
    ((renderDisjoint before left gap right after).drop (before.length + left.length)).take
      gap.length = gap := by
  rw [← List.length_append, renderDisjoint, List.drop_left, List.take_left]

/-- A text merge uses the NUL heuristic on a bounded prefix of each blob. -/
def binary (bytes : List UInt8) : Bool := (bytes.take 8000).contains 0

theorem zero_prefix_is_binary (bytes : List UInt8) :
    binary (0 :: bytes) = true := by simp [binary, List.take_succ_cons]

/-- `-X ours` / `-X theirs`: which side a conflicting hunk takes. -/
inductive Favor where
  | neither | ours | theirs
  deriving DecidableEq

inductive Hunk (α : Type) where
  | clean (lines : List α)
  | conflict (ours theirs : List α)
  deriving DecidableEq

/-- One overlapping region after both sides' edits are rendered. -/
def resolveHunk [DecidableEq α] (favor : Favor) (ours theirs : List α) : Hunk α :=
  if ours = theirs then .clean ours
  else match favor with
    | .neither => .conflict ours theirs
    | .ours => .clean ours
    | .theirs => .clean theirs

/-- Resolving the conflict a default merge records, by keeping one side. -/
def keepSide (keepOurs : Bool) : Hunk α → List α
  | .clean lines => lines
  | .conflict ours theirs => if keepOurs then ours else theirs

theorem favored_hunks_never_conflict [DecidableEq α] (ours theirs : List α) :
    (∃ lines, resolveHunk .ours ours theirs = .clean lines) ∧
    (∃ lines, resolveHunk .theirs ours theirs = .clean lines) := by
  by_cases h : ours = theirs <;> simp [resolveHunk, h]

/-- A favored merge equals resolving the default merge's markers to that side. -/
theorem favor_matches_marker_resolution [DecidableEq α] (ours theirs : List α) :
    resolveHunk .ours ours theirs = .clean (keepSide true (resolveHunk .neither ours theirs)) ∧
    resolveHunk .theirs ours theirs =
      .clean (keepSide false (resolveHunk .neither ours theirs)) := by
  by_cases h : ours = theirs
  · subst h; simp [resolveHunk, keepSide]
  · simp [resolveHunk, keepSide, h]

/-- Whitespace options decide which sides still have edits. A side with no
remaining edit contributes nothing, so the other side's file is the result. -/
def oneSided (oursEdited theirsEdited : Bool) (ours theirs : List α) : Option (List α) :=
  if !oursEdited then some theirs
  else if !theirsEdited then some ours
  else none

theorem unedited_side_yields_other (ours theirs : List α) :
    oneSided false true ours theirs = some theirs ∧
    oneSided true false ours theirs = some ours ∧
    oneSided false false ours theirs = some theirs := by
  simp [oneSided]

/-- `merge --squash` publication cuts, in order. -/
inductive SquashCut where
  | preflight | journal | checkout | index | message | done
  deriving DecidableEq

structure SquashView where
  headMoved : Bool
  mergeHead : Bool
  indexNew : Bool
  squashMsg : Bool
  journal : Bool
  deriving DecidableEq

def squashView : SquashCut → SquashView
  | .preflight => ⟨false, false, false, false, false⟩
  | .journal => ⟨false, false, false, false, true⟩
  | .checkout => ⟨false, false, false, false, true⟩
  | .index => ⟨false, false, true, false, true⟩
  | .message => ⟨false, false, true, true, true⟩
  | .done => ⟨false, false, true, true, false⟩

/-- `--continue` finishes a squash whose index is published; `--abort`
restores the pre-squash view from any journaled cut. -/
def squashContinue (cut : SquashCut) : Option SquashView :=
  match cut with
  | .index | .message => some (squashView .done)
  | .done => some (squashView .done)
  | _ => none

def squashAbort (cut : SquashCut) : SquashView :=
  match cut with
  | .done => squashView .done
  | _ => squashView .preflight

theorem squash_never_moves_head_or_writes_merge_head (cut : SquashCut) :
    (squashView cut).headMoved = false ∧ (squashView cut).mergeHead = false := by
  cases cut <;> simp [squashView]

theorem squash_message_follows_index (cut : SquashCut) :
    (squashView cut).squashMsg = true → (squashView cut).indexNew = true := by
  cases cut <;> simp [squashView]

theorem squash_recovery_converges (cut : SquashCut) :
    (squashView cut).journal = true →
      (squashAbort cut = squashView .preflight) ∧
      ((squashView cut).indexNew = true → squashContinue cut = some (squashView .done)) := by
  cases cut <;> simp [squashView, squashAbort, squashContinue]

/-- `merge.conflictStyle` for one conflict region. `pre` and `suf` are the
lines both sides share at the region's ends, `left`/`right` the differing
middles and `base` the whole base range. Markers are opaque tokens. -/
inductive ConflictStyle where
  | merge
  | diff3
  | zdiff3
  deriving DecidableEq

structure Region (α : Type) where
  pre : List α
  left : List α
  right : List α
  suf : List α
  base : List α

def renderRegion (start split close mark : α) : ConflictStyle → Region α → List α
  | .merge, r => r.pre ++ [start] ++ r.left ++ [split] ++ r.right ++ [close] ++ r.suf
  | .zdiff3, r =>
      r.pre ++ [start] ++ r.left ++ [mark] ++ r.base ++ [split] ++ r.right ++ [close] ++ r.suf
  | .diff3, r =>
      [start] ++ (r.pre ++ r.left ++ r.suf) ++ [mark] ++ r.base ++ [split] ++
        (r.pre ++ r.right ++ r.suf) ++ [close]

/-- zdiff3 is the merge style with the base section inserted after "ours". -/
theorem zdiff3_is_merge_with_base (start split close mark : α) (r : Region α) :
    renderRegion start split close mark .zdiff3 r =
        (r.pre ++ [start] ++ r.left) ++ ([mark] ++ r.base) ++
          ([split] ++ r.right ++ [close] ++ r.suf) ∧
      renderRegion start split close mark .merge r =
        (r.pre ++ [start] ++ r.left) ++ ([split] ++ r.right ++ [close] ++ r.suf) := by
  constructor <;> simp [renderRegion]

/-- diff3 keeps each side whole: "ours" follows the opening marker intact. -/
theorem diff3_keeps_ours_whole (start split close mark : α) (r : Region α) :
    ∃ rest, renderRegion start split close mark .diff3 r =
      [start] ++ (r.pre ++ r.left ++ r.suf) ++ rest :=
  ⟨[mark] ++ r.base ++ [split] ++ (r.pre ++ r.right ++ r.suf) ++ [close],
    by simp [renderRegion]⟩

/-- Every style shows the same base range, or none for the merge style. -/
theorem styles_share_the_base (start split close mark : α) (r : Region α) :
    (∃ head tail, renderRegion start split close mark .zdiff3 r =
        head ++ [mark] ++ r.base ++ [split] ++ tail) ∧
      (∃ head tail, renderRegion start split close mark .diff3 r =
        head ++ [mark] ++ r.base ++ [split] ++ tail) := by
  constructor
  · exact ⟨r.pre ++ [start] ++ r.left, r.right ++ [close] ++ r.suf, by simp [renderRegion]⟩
  · exact ⟨[start] ++ (r.pre ++ r.left ++ r.suf), (r.pre ++ r.right ++ r.suf) ++ [close],
      by simp [renderRegion]⟩

end RgitSpec.Merge
