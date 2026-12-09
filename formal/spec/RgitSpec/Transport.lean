import Init.Omega

namespace RgitSpec.Transport

inductive Scheme where
  | http | https | ssh | local | denied
  deriving DecidableEq

/-- An endpoint carries its classification after rewrite and after any redirect.
The policy model receives classifications from its URL parser. -/
def mayDial (endpoint : Scheme) (execRequested : Bool) : Bool :=
  !execRequested && (match endpoint with
    | .http | .https | .ssh => true
    | .local | .denied => false)

theorem forbidden_execution_cannot_dial (endpoint : Scheme) :
    mayDial endpoint true = false := by
  simp [mayDial]

theorem denied_rewrite_cannot_dial (execRequested : Bool) :
    mayDial .denied execRequested = false := by
  cases execRequested <;> decide

theorem local_transport_cannot_dial (execRequested : Bool) :
    mayDial .local execRequested = false := by
  cases execRequested <;> decide

inductive Header where
  | flush | delim | responseEnd | data (length : Nat)
  deriving DecidableEq

def classify (length : Nat) : Option Header :=
  match length with
  | 0 => some .flush
  | 1 => some .delim
  | 2 => some .responseEnd
  | 3 => none
  | n + 4 => if n ≤ 65516 then some (.data n) else none

theorem data_respects_frame_limit (length payload : Nat)
    (h : classify length = some (.data payload)) :
    payload + 4 = length ∧ length ≤ 65520 := by
  match length with
  | 0 | 1 | 2 | 3 => simp [classify] at h
  | n + 4 =>
    simp only [classify] at h
    split at h
    · cases h
      omega
    · contradiction

/-- Pack and ref effects can begin only after validation and a protected CAS.
Cancellation is checked before the first public effect. -/
def mayPublish (validated casMatches cancelled : Bool) : Bool :=
  validated && casMatches && !cancelled

theorem failed_precondition_stops_publication (validated casMatches cancelled : Bool)
    (h : mayPublish validated casMatches cancelled = true) :
    validated = true ∧ casMatches = true ∧ cancelled = false := by
  cases validated <;> cases casMatches <;> cases cancelled <;> simp_all [mayPublish]

/-- A shallow transfer first records new cuts, then indexes the corresponding
pack, then removes cuts whose ancestry is available. -/
inductive Cutover where
  | previous | added | indexed | complete
  deriving DecidableEq

def newCommitVisible (phase : Cutover) : Bool :=
  phase == .indexed || phase == .complete

def newCutVisible (phase : Cutover) : Bool :=
  phase != .previous

def oldCutVisible (phase : Cutover) : Bool :=
  phase != .complete

theorem indexed_shallow_commit_has_cut (phase : Cutover)
    (h : newCommitVisible phase = true) : newCutVisible phase = true := by
  cases phase <;> simp_all [newCommitVisible, newCutVisible]

theorem old_cut_removed_after_index (phase : Cutover)
    (h : oldCutVisible phase = false) : newCommitVisible phase = true := by
  cases phase <;> simp_all [oldCutVisible, newCommitVisible]

/-- Zero denotes an absent ref. Force replaces the ancestry check and an
explicit lease still compares the complete advertised ref value. -/
def mayUpdate (old : Nat) (lease : Option Nat) (force fastForward : Bool) : Bool :=
  match lease with
  | some expected => old == expected
  | none => force || fastForward

theorem lease_requires_expected_value (actual expected : Nat) (force fastForward : Bool)
    (h : mayUpdate actual (some expected) force fastForward = true) : actual = expected := by
  simpa [mayUpdate] using h

def deltaBaseAllowed (base entry depth : Nat) : Bool :=
  decide (12 ≤ base ∧ base < entry ∧ depth < 50)

theorem delta_base_precedes_entry_and_bounds_depth (base entry depth : Nat)
    (h : deltaBaseAllowed base entry depth = true) :
    12 ≤ base ∧ 0 < entry - base ∧ depth + 1 ≤ 50 := by
  simp [deltaBaseAllowed] at h
  omega

/-- Only protected configuration contributes a directory allowance. -/
def mayUseLocalCommand (owned protectedDirectory : Bool) : Bool :=
  owned || protectedDirectory

theorem local_command_requires_repository_trust (owned allowed : Bool)
    (h : mayUseLocalCommand owned allowed = true) : owned = true ∨ allowed = true := by
  cases owned <;> cases allowed <;> simp_all [mayUseLocalCommand]

def hasLiteralHead (argument : List Nat) : Bool :=
  match argument with
  | [] => false
  | first :: _ => first != 45

theorem target_first_not_option (argument : List Nat)
    (h : hasLiteralHead argument = true) :
    ∃ first rest, argument = first :: rest ∧ first ≠ 45 := by
  cases argument with
  | nil => simp [hasLiteralHead] at h
  | cons first rest => exact ⟨first, rest, rfl, by simpa [hasLiteralHead] using h⟩

def quoteFragment (byte : Nat) : List Nat :=
  if byte = 39 then [39, 92, 39, 39] else [byte]

theorem quote_fragment_for_apostrophe : quoteFragment 39 = [39, 92, 39, 39] := rfl

end RgitSpec.Transport
