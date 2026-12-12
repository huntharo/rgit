import Init.Omega

namespace RgitSpec.Transport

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

def deltaBaseAllowed (base entry depth : Nat) : Bool :=
  decide (12 ≤ base ∧ base < entry ∧ depth < 50)

theorem delta_base_precedes_entry_and_bounds_depth (base entry depth : Nat)
    (h : deltaBaseAllowed base entry depth = true) :
    12 ≤ base ∧ 0 < entry - base ∧ depth + 1 ≤ 50 := by
  simp [deltaBaseAllowed] at h
  omega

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

/-! ### PWR-482: read-only daemon transport, protocol policy and fetch records -/

/-- Approved endpoint classes, including the anonymous `git://` daemon. -/
inductive Endpoint where
  | http | https | ssh | daemon | file
  deriving DecidableEq

/-- `protocol.<name>.allow` and `protocol.allow` values. -/
inductive ProtocolPolicy where
  | always | never | user
  deriving DecidableEq

/-- Git's defaults: network schemes are `always`, local repositories `user`. -/
def defaultPolicy : Endpoint → ProtocolPolicy
  | .file => .user
  | _ => .always

def permits : ProtocolPolicy → Bool → Bool
  | .always, _ => true
  | .never, _ => false
  | .user, fromUser => fromUser

/-- The daemon carries no authentication, so it never publishes remote refs. -/
def readOnly : Endpoint → Bool
  | .daemon => true
  | _ => false

/-- An environment allowlist replaces configuration; otherwise the specific
policy wins over the general one, which wins over the built-in default. -/
def mayConnect (endpoint : Endpoint) (push : Bool) (allowList : Option (List Endpoint))
    (specific general : Option ProtocolPolicy) (fromUser : Bool) : Bool :=
  !(push && readOnly endpoint) &&
    match allowList with
    | some allowed => allowed.contains endpoint
    | none => permits ((specific.or general).getD (defaultPolicy endpoint)) fromUser

theorem daemon_never_pushes (allowList : Option (List Endpoint))
    (specific general : Option ProtocolPolicy) (fromUser : Bool) :
    mayConnect .daemon true allowList specific general fromUser = false := by
  simp [mayConnect, readOnly]

theorem never_policy_refuses (endpoint : Endpoint) (push : Bool)
    (general : Option ProtocolPolicy) (fromUser : Bool) :
    mayConnect endpoint push none (some .never) general fromUser = false := by
  cases push <;> simp [mayConnect, permits, Option.or]

theorem allow_list_excludes_unlisted (endpoint : Endpoint) (push : Bool)
    (allowed : List Endpoint) (specific general : Option ProtocolPolicy) (fromUser : Bool)
    (h : endpoint ∉ allowed) :
    mayConnect endpoint push (some allowed) specific general fromUser = false := by
  cases push <;> simp [mayConnect, h]

theorem user_policy_requires_operator (endpoint : Endpoint) (push : Bool)
    (general : Option ProtocolPolicy)
    (h : mayConnect endpoint push none (some .user) general false = true) : False := by
  cases push <;> simp [mayConnect, permits, Option.or] at h

theorem default_daemon_fetch_is_permitted (fromUser : Bool) :
    mayConnect .daemon false none none none fromUser = true := by
  simp [mayConnect, readOnly, permits, defaultPolicy, Option.or]

end RgitSpec.Transport
