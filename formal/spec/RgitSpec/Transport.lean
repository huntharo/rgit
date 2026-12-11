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

/-- Fetch publication: the verified pack, then tracking refs (each files ref
after its reflog line), then `FETCH_HEAD`. -/
inductive FetchPhase where
  | previous | packed | logged | refs | fetchHead
  deriving DecidableEq

def phaseRank : FetchPhase → Nat
  | .previous => 0
  | .packed => 1
  | .logged => 2
  | .refs => 3
  | .fetchHead => 4

def packVisible (phase : FetchPhase) : Bool := decide (1 ≤ phaseRank phase)
def reflogLineVisible (phase : FetchPhase) : Bool := decide (2 ≤ phaseRank phase)
def refVisible (phase : FetchPhase) : Bool := decide (3 ≤ phaseRank phase)
def fetchHeadVisible (phase : FetchPhase) : Bool := decide (4 ≤ phaseRank phase)

theorem fetch_head_names_published_refs (phase : FetchPhase)
    (h : fetchHeadVisible phase = true) :
    refVisible phase = true ∧ packVisible phase = true := by
  cases phase <;> simp_all [fetchHeadVisible, refVisible, packVisible, phaseRank]

theorem logged_ref_update_names_visible_objects (phase : FetchPhase)
    (h : reflogLineVisible phase = true) : packVisible phase = true := by
  cases phase <;> simp_all [reflogLineVisible, packVisible, phaseRank]

theorem published_ref_was_logged_first (phase : FetchPhase)
    (h : refVisible phase = true) : reflogLineVisible phase = true := by
  cases phase <;> simp_all [refVisible, reflogLineVisible, phaseRank]

/-- Reflog classification of a tracking update: absent → storing head,
ancestor → fast-forward, otherwise forced-update. -/
inductive FetchLog where
  | storingHead | fastForward | forcedUpdate
  deriving DecidableEq

def classify_update (old : Option Nat) (descends : Bool) : FetchLog :=
  match old with
  | none => .storingHead
  | some _ => if descends then .fastForward else .forcedUpdate

theorem non_descendant_update_is_forced (old : Nat) :
    classify_update (some old) false = .forcedUpdate := rfl

theorem new_ref_is_stored (descends : Bool) :
    classify_update none descends = .storingHead := rfl

end RgitSpec.Transport
