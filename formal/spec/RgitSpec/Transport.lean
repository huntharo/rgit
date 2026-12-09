import Init.Omega

namespace RgitSpec.Transport

inductive Scheme where
  | http | https | ssh | denied
  deriving DecidableEq

/-- An endpoint carries its classification after rewrite and after any redirect.
The policy model receives classifications from its URL parser. -/
def mayDial (endpoint : Scheme) (execRequested : Bool) : Bool :=
  !execRequested && decide (endpoint ≠ .denied)

theorem forbidden_execution_cannot_dial (endpoint : Scheme) :
    mayDial endpoint true = false := by
  simp [mayDial]

theorem denied_rewrite_cannot_dial (execRequested : Bool) :
    mayDial .denied execRequested = false := by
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

end RgitSpec.Transport
