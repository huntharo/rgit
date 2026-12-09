import Std

namespace RgitSpec.Index

abbrev PathBytes := List UInt8

structure Entry where
  path : PathBytes
  stage : Fin 4
  mode : Nat
  deriving DecidableEq

def ValidMode (mode : Nat) : Prop :=
  mode ∈ [0o100644, 0o100755, 0o120000, 0o160000]

private abbrev entryCompare : Entry → Entry → Ordering :=
  compareLex (compareOn Entry.path) (compareOn (fun e => e.stage.val))

def Before (a b : Entry) : Prop := entryCompare a b = .lt

def Coexist (a b : Entry) : Prop :=
  a.path = b.path → a.stage ≠ 0 ∧ b.stage ≠ 0 ∧ a.stage ≠ b.stage

def Valid (entries : List Entry) : Prop :=
  entries.Pairwise Before ∧ entries.Pairwise Coexist ∧ ∀ e ∈ entries, ValidMode e.mode

def keepWith (incoming old : Entry) : Bool :=
  decide (old.path = incoming.path → incoming.stage ≠ 0 ∧ old.stage ≠ 0 ∧ incoming.stage ≠ old.stage)

def remove (path : PathBytes) (entries : List Entry) : List Entry :=
  entries.filter (fun e => e.path != path)

/-- Replace the existing slot. Installing stage 0 removes every conflict
stage for the path; installing a conflict stage removes stage 0. -/
def insert (entry : Entry) (entries : List Entry) : List Entry :=
  (entry :: entries.filter (keepWith entry)).mergeSort (fun a b => (entryCompare a b).isLE)

def resolve (entry : Entry) (entries : List Entry) : List Entry :=
  insert { entry with stage := 0 } entries

theorem stage_zero_exclusive {entries : List Entry} (valid : Valid entries)
    (pair : [a, b].Sublist entries) (samePath : a.path = b.path) :
    a.stage ≠ 0 ∧ b.stage ≠ 0 ∧ a.stage ≠ b.stage :=
  (List.pairwise_cons.mp (valid.2.1.sublist pair)).1 b (by simp) samePath

theorem remove_preserves {entries : List Entry} (h : Valid entries) :
    Valid (remove path entries) :=
  ⟨h.1.sublist List.filter_sublist, h.2.1.sublist List.filter_sublist,
    fun e he => h.2.2 e (List.mem_filter.mp he).1⟩

private theorem coexist_symm (h : Coexist a b) : Coexist b a := by
  intro path
  obtain ⟨first, second, stages⟩ := h path.symm
  exact ⟨second, first, stages.symm⟩

theorem insert_preserves {entry : Entry} {entries : List Entry}
    (valid : Valid entries) (mode : ValidMode entry.mode) : Valid (insert entry entries) := by
  let input := entry :: entries.filter (keepWith entry)
  let le := fun a b => (entryCompare a b).isLE
  have coexist : input.Pairwise Coexist := by
    apply List.pairwise_cons.mpr
    refine ⟨?_, valid.2.1.sublist List.filter_sublist⟩
    intro old member samePath
    have kept := (List.mem_filter.mp member).2
    exact (of_decide_eq_true kept) samePath.symm
  have sortedCoexist := coexist.perm (List.mergeSort_perm input le).symm coexist_symm
  have sorted := List.pairwise_mergeSort (le := le)
    (fun _ _ _ => Std.TransCmp.isLE_trans (cmp := entryCompare))
    (fun a b => by
      change (entryCompare a b).isLE || (entryCompare b a).isLE
      rw [Std.OrientedCmp.eq_swap (cmp := entryCompare) (a := b) (b := a)]
      cases entryCompare a b <;> decide) input
  refine ⟨?_, sortedCoexist, ?_⟩
  · apply (sorted.and sortedCoexist).imp
    intro a b ⟨ordered, together⟩
    change (entryCompare a b).isLE = true at ordered
    change entryCompare a b = .lt
    cases cmp : entryCompare a b with
    | lt => rfl
    | gt => simp [cmp] at ordered
    | eq =>
      have same := compareLex_eq_eq.mp cmp
      have path := Std.LawfulEqOrd.compare_eq_iff_eq.mp same.1
      have stage := Fin.ext ((Nat.compare_eq_eq).mp same.2)
      exact False.elim ((together path).2.2 stage)
  · intro e member
    have h : e ∈ input := List.mem_mergeSort.mp member
    rcases List.mem_cons.mp h with eq | old
    · exact eq ▸ mode
    · exact valid.2.2 e (List.mem_filter.mp old).1

theorem resolve_preserves {entry : Entry} {entries : List Entry}
    (valid : Valid entries) (mode : ValidMode entry.mode) : Valid (resolve entry entries) :=
  insert_preserves valid mode

theorem inserted_entry_present (entry : Entry) (entries : List Entry) :
    entry ∈ insert entry entries := by
  simp [insert]

theorem resolve_replaces_all_stages {entry e : Entry} {entries : List Entry}
    (member : e ∈ resolve entry entries) (samePath : e.path = entry.path) :
    e = { entry with stage := 0 } := by
  unfold resolve insert at member
  rcases List.mem_cons.mp (List.mem_mergeSort.mp member) with eq | old
  · exact eq
  · have kept := (List.mem_filter.mp old).2
    exact False.elim (((of_decide_eq_true kept) samePath).1 rfl)

end RgitSpec.Index
