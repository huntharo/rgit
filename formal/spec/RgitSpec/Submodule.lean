namespace RgitSpec.Submodule

/-! Submodule policy decisions from PWR-458.

The model covers three pure decisions: Git's protocol allow policy for a
transport a submodule operation starts on the operator's behalf, which
gitlink changes status reports under each ignore mode, and which configured
`update` strategies may run. Repository I/O, URL parsing and the transport
itself are outside the model and covered by the Rust oracles. -/

/-- Values of `protocol.allow` and `protocol.<name>.allow`. -/
inductive Policy where
  | always | never | user
  deriving DecidableEq

/-- The transports a submodule can name after URL validation. -/
inductive Scheme where
  | file | http | https | ssh
  deriving DecidableEq

/-- A submodule transport is never "from the user", so `user` denies it.
`allowList` models `GIT_ALLOW_PROTOCOL`: when present it alone decides.
Otherwise the protected scheme rule, then the general rule, then the
default decide; only `file` defaults to `user`. -/
def submoduleTransportAllowed (allowList : Option (List Scheme)) (specific general : Option Policy)
    (scheme : Scheme) : Bool :=
  match allowList with
  | some list => list.contains scheme
  | none =>
    match specific.orElse (fun _ => general) with
    | some .always => true
    | some .never => false
    | some .user => false
    | none => scheme != .file

theorem file_needs_an_explicit_allow :
    submoduleTransportAllowed none none none .file = false := by
  rfl

theorem user_policy_never_admits_a_submodule_transport (scheme : Scheme) (general : Option Policy) :
    submoduleTransportAllowed none (some .user) general scheme = false := by
  rfl

theorem scheme_rule_overrides_general_rule (scheme : Scheme) :
    submoduleTransportAllowed none (some .never) (some .always) scheme = false ∧
      submoduleTransportAllowed none (some .always) (some .never) scheme = true := by
  constructor <;> rfl

theorem allow_list_is_exact (list : List Scheme) (specific general : Option Policy) (scheme : Scheme) :
    submoduleTransportAllowed (some list) specific general scheme = list.contains scheme := by
  rfl

/-- `--ignore-submodules` modes in increasing strength. -/
inductive Ignore where
  | none | untracked | dirty | all
  deriving DecidableEq

/-- The worktree flags status reports for a populated gitlink
(porcelain v2 `S<c><m><u>`); `none` means no entry. -/
structure Flags where
  commit : Bool
  modified : Bool
  untracked : Bool
  deriving DecidableEq

def observed (mode : Ignore) (commit modified untracked : Bool) : Option Flags :=
  let flags : Flags :=
    { commit := commit
      modified := modified && (mode == .none || mode == .untracked)
      untracked := untracked && mode == .none }
  if mode == .all then none
  else if flags.commit || flags.modified || flags.untracked then some flags
  else none

theorem ignore_all_hides_every_change (commit modified untracked : Bool) :
    observed .all commit modified untracked = none := by
  rfl

theorem ignore_dirty_reports_only_moved_commits (modified untracked : Bool) :
    observed .dirty false modified untracked = none ∧
      (observed .dirty true modified untracked).isSome = true := by
  cases modified <;> cases untracked <;> decide

theorem ignore_untracked_never_reports_untracked (commit modified untracked : Bool) :
    ∀ flags, observed .untracked commit modified untracked = some flags → flags.untracked = false := by
  intro flags h
  cases commit <;> cases modified <;> cases untracked <;> simp [observed] at h <;>
    (try subst h) <;> rfl

/-- Configured `update` values as tokens: a leading `!` names a command. -/
inductive UpdateToken where
  | checkout | merge | rebase | none | command | other

inductive Strategy where
  | checkout | merge | rebase | none
  deriving DecidableEq

def parseUpdate : UpdateToken → Option Strategy
  | .checkout => some .checkout
  | .merge => some .merge
  | .rebase => some .rebase
  | .none => some .none
  | .command => Option.none
  | .other => Option.none

theorem update_commands_are_refused : parseUpdate .command = Option.none := by
  rfl

theorem accepted_strategies_run_no_program (token : UpdateToken) (strategy : Strategy)
    (h : parseUpdate token = some strategy) : token ≠ .command := by
  intro hc
  subst hc
  simp [parseUpdate] at h

end RgitSpec.Submodule
