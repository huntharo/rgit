namespace RgitSpec.ResolveUndo

/-! Resolve-undo (`REUC`) model for PWR-460.

Each path is absent, resolved at stage 0, or conflicted with optional stage
1 to 3 slots. A record keeps the conflict stages removed when the path was
resolved. In-place index edits record removed stages slot by slot;
`update-index --unresolve` and `checkout -m` consume a record to restore the
stages; rebuilding the index from trees discards every record. -/

abbrev PathBytes := List UInt8

/-- An index slot: mode and object identity. -/
structure Slot where
  mode : Nat
  oid : Nat
  deriving DecidableEq

/-- Stages 1 (base), 2 (ours) and 3 (theirs). -/
structure Stages where
  base : Option Slot
  ours : Option Slot
  theirs : Option Slot
  deriving DecidableEq

inductive PathState where
  | absent
  | resolved (slot : Slot)
  | conflict (stages : Stages)
  deriving DecidableEq

structure State where
  index : PathBytes → PathState
  records : PathBytes → Option Stages

def set {α : Type} (f : PathBytes → α) (p : PathBytes) (v : α) : PathBytes → α :=
  fun q => if q = p then v else f q

/-- A removed stage replaces its slot in an existing record. -/
def recordSlots (old : Option Stages) (removed : Stages) : Stages :=
  match old with
  | none => removed
  | some old =>
    { base := removed.base.or old.base
      ours := removed.ours.or old.ours
      theirs := removed.theirs.or old.theirs }

/-- Resolve `p` to `slot` (or remove it with `none`), recording the
conflict stages that leave the index. -/
def resolve (st : State) (p : PathBytes) (slot : Option Slot) : State :=
  let next := match slot with
    | some slot => PathState.resolved slot
    | none => PathState.absent
  match st.index p with
  | .conflict stages =>
    { index := set st.index p next
      records := set st.records p (some (recordSlots (st.records p) stages)) }
  | _ => { st with index := set st.index p next }

/-- Restore a recorded conflict; unmerged paths and paths without a record
are unchanged. -/
def unresolve (st : State) (p : PathBytes) : State :=
  match st.index p, st.records p with
  | .conflict _, _ => st
  | _, some stages =>
    { index := set st.index p (.conflict stages)
      records := set st.records p none }
  | _, none => st

/-- `read-tree`, `reset` and branch checkout rebuild the index from trees. -/
def rebuild (tree : PathBytes → PathState) : State :=
  { index := tree, records := fun _ => none }

theorem set_same {α : Type} (f : PathBytes → α) (p : PathBytes) (v : α) :
    set f p v p = v := by
  simp [set]

theorem set_other {α : Type} (f : PathBytes → α) {p q : PathBytes} (v : α) (h : q ≠ p) :
    set f p v q = f q := by
  simp [set, h]

/-- Resolving a conflict with no earlier record and undoing it restores
exactly the original stages and leaves no record behind. -/
theorem unresolve_restores_resolved_conflict (st : State) (p : PathBytes)
    (stages : Stages) (slot : Option Slot)
    (conflicted : st.index p = .conflict stages) (fresh : st.records p = none) :
    (unresolve (resolve st p slot) p).index p = .conflict stages ∧
      (unresolve (resolve st p slot) p).records p = none := by
  cases slot <;>
    simp [unresolve, resolve, conflicted, fresh, recordSlots, set_same]

theorem resolve_preserves_other (st : State) {p q : PathBytes} (slot : Option Slot)
    (other : q ≠ p) :
    (resolve st p slot).index q = st.index q ∧ (resolve st p slot).records q = st.records q := by
  unfold resolve
  cases st.index p <;> simp [set_other _ _ other]

theorem unresolve_preserves_other (st : State) {p q : PathBytes} (other : q ≠ p) :
    (unresolve st p).index q = st.index q ∧ (unresolve st p).records q = st.records q := by
  unfold unresolve
  cases st.index p <;> cases st.records p <;> simp [set_other _ _ other]

/-- Recording and restoring one path never changes another path. -/
theorem resolve_and_unresolve_preserve_other_paths (st : State) {p q : PathBytes}
    (slot : Option Slot) (other : q ≠ p) :
    (unresolve (resolve st p slot) p).index q = st.index q ∧
      (unresolve (resolve st p slot) p).records q = st.records q := by
  obtain ⟨index, records⟩ := unresolve_preserves_other (resolve st p slot) other
  obtain ⟨index', records'⟩ := resolve_preserves_other st slot other
  exact ⟨index.trans index', records.trans records'⟩

/-- A slot removed by a later resolution replaces that slot of an older
record; absent stages keep the older slot. -/
theorem record_slots_prefer_removed (old : Stages) (removed : Stages) :
    (removed.ours.isSome → (recordSlots (some old) removed).ours = removed.ours) ∧
      (removed.ours = none → (recordSlots (some old) removed).ours = old.ours) := by
  cases h : removed.ours <;> simp [recordSlots, h, Option.or]

/-- Without a record, `--unresolve` leaves the state unchanged. -/
theorem unresolve_without_record_is_identity (st : State) (p : PathBytes)
    (none_recorded : st.records p = none) :
    unresolve st p = st := by
  unfold unresolve
  split <;> simp_all

/-- A still-conflicted path is never overwritten by an older record. -/
theorem unresolve_keeps_live_conflicts (st : State) (p : PathBytes) (stages : Stages)
    (conflicted : st.index p = .conflict stages) :
    unresolve st p = st := by
  simp [unresolve, conflicted]

/-- Rebuilding the index from trees discards every resolve-undo record. -/
theorem rebuild_discards_records (tree : PathBytes → PathState) (p : PathBytes) :
    (rebuild tree).records p = none := rfl

end RgitSpec.ResolveUndo
