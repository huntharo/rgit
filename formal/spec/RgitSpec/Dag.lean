import Std

namespace RgitSpec.Dag

/-- Edges point from children to parents. A strictly increasing rank on
edges witnesses acyclicity, independent of any commit timestamps. -/
structure Graph (size : Nat) where
  parents : Fin size → List (Fin size)
  rank : Fin size → Nat
  increases : ∀ child parent, parent ∈ parents child → rank child < rank parent

inductive Ancestor (g : Graph size) (tip : Fin size) : Fin size → Prop where
  | self : Ancestor g tip tip
  | parent : Ancestor g tip child → parent ∈ g.parents child → Ancestor g tip parent

theorem ancestor_trans (h₁ : Ancestor g tip middle) (h₂ : Ancestor g middle base) :
    Ancestor g tip base := by
  induction h₂ with
  | self => exact h₁
  | parent _ edge ih => exact .parent ih edge

theorem strict_ancestor_rank {g : Graph size} (path : Ancestor g tip base)
    (different : tip ≠ base) : g.rank tip < g.rank base := by
  induction path with
  | self => exact False.elim (different rfl)
  | @parent child parent trail edge ih =>
    by_cases same : tip = child
    · subst child
      exact g.increases _ _ edge
    · exact Nat.lt_trans (ih same) (g.increases _ _ edge)

def CommonAncestor (g : Graph size) (left right base : Fin size) : Prop :=
  Ancestor g left base ∧ Ancestor g right base

def BestCommonAncestors (g : Graph size) (left right : Fin size) (bases : List (Fin size)) : Prop :=
  ∀ base, base ∈ bases ↔ CommonAncestor g left right base ∧
    ¬ ∃ other, other ≠ base ∧ CommonAncestor g left right other ∧ Ancestor g other base

/-- A certificate for a successful Kahn traversal. The next node has no
unprocessed child, and every vertex occurs exactly once. -/
structure KahnOrder (g : Graph size) where
  nodes : List (Fin size)
  allNodes : ∀ node, node ∈ nodes
  childrenFirst : nodes.Pairwise (fun earlier later =>
    earlier ≠ later ∧ earlier ∉ g.parents later)

abbrev Mask (size : Nat) := Fin size → Bool

def seed (tip : Fin size) : Mask size := fun node => node == tip

def propagate (g : Graph size) (mask : Mask size) (child : Fin size) : Mask size :=
  fun node => mask node || (mask child && (g.parents child).contains node)

def paint (g : Graph size) (nodes : List (Fin size)) (mask : Mask size) : Mask size :=
  nodes.foldl (propagate g) mask

private theorem paint_keeps {g : Graph size} {nodes : List (Fin size)} {mask : Mask size}
    (bit : mask node = true) : paint g nodes mask node = true := by
  induction nodes generalizing mask with
  | nil => exact bit
  | cons child rest ih => exact ih (by simp [propagate, bit])

private theorem paint_unchanged {g : Graph size} {nodes : List (Fin size)} {mask : Mask size}
    (noIncoming : ∀ child ∈ nodes, node ∉ g.parents child) :
    paint g nodes mask node = mask node := by
  induction nodes generalizing mask with
  | nil => rfl
  | cons child rest ih =>
    change paint g rest (propagate g mask child) node = mask node
    rw [ih (fun x hx => noIncoming x (List.mem_cons_of_mem _ hx))]
    simp [propagate, noIncoming child (by simp)]

private theorem paint_sound {g : Graph size} {nodes : List (Fin size)} {tip : Fin size}
    {mask : Mask size} (initial : ∀ node, mask node = true → Ancestor g tip node) :
    ∀ node, paint g nodes mask node = true → Ancestor g tip node := by
  induction nodes generalizing mask with
  | nil => exact initial
  | cons child rest ih =>
    apply ih
    intro node bit
    simp only [propagate, Bool.or_eq_true, Bool.and_eq_true, List.contains_iff_mem] at bit
    exact bit.elim (initial node) (fun ⟨marked, edge⟩ => .parent (initial child marked) edge)

theorem topological_mask_sound {g : Graph size} {nodes : List (Fin size)} {tip base : Fin size}
    (painted : paint g nodes (seed tip) base = true) : Ancestor g tip base := by
  apply paint_sound _ base painted
  intro node bit
  have eq : node = tip := by simpa [seed] using bit
  subst node
  exact .self

private theorem final_mask_closed (order : KahnOrder g) (edge : parent ∈ g.parents child)
    (childBit : paint g order.nodes mask child = true) :
    paint g order.nodes mask parent = true := by
  obtain ⟨before, after, split⟩ := List.append_of_mem (order.allNodes child)
  have noIncoming : ∀ x ∈ child :: after, child ∉ g.parents x := by
    have pair := order.childrenFirst
    rw [split, List.pairwise_append] at pair
    intro x member
    rcases List.mem_cons.mp member with eq | inAfter
    · subst x
      exact fun h => Nat.lt_irrefl _ (g.increases _ _ h)
    · exact ((List.pairwise_cons.mp pair.2.1).1 x inAfter).2
  rw [split] at childBit ⊢
  simp only [paint, List.foldl_append] at childBit ⊢
  rw [show List.foldl (propagate g) (List.foldl (propagate g) mask before) (child :: after) child =
      List.foldl (propagate g) mask before child from paint_unchanged noIncoming] at childBit
  change paint g after (propagate g (paint g before mask) child) parent = true
  apply paint_keeps
  simp [propagate, paint, childBit, edge]

theorem topological_mask_exact (order : KahnOrder g) :
    paint g order.nodes (seed tip) base = true ↔ Ancestor g tip base := by
  refine ⟨topological_mask_sound, ?_⟩
  intro path
  induction path with
  | self => exact paint_keeps (by simp [seed])
  | parent _ edge ih => exact final_mask_closed order edge ih

/-- Two independent bits are propagated in the same child-before-parent order. -/
def masks {g : Graph size} (order : KahnOrder g) (left right : Fin size) :=
  (paint g order.nodes (seed left), paint g order.nodes (seed right))

def commonBit {g : Graph size} (order : KahnOrder g) (left right base : Fin size) : Bool :=
  (masks order left right).1 base && (masks order left right).2 base

theorem two_tip_mask_exact (order : KahnOrder g) :
    commonBit order left right base = true ↔ CommonAncestor g left right base := by
  simp [commonBit, masks, CommonAncestor, topological_mask_exact]

/-- Reference selector for the optimality specification. This enumerates
possible dominators and serves as a comparison for faster implementations. -/
def bestBases {g : Graph size} (order : KahnOrder g) (left right : Fin size) : List (Fin size) :=
  order.nodes.filter fun base =>
    commonBit order left right base &&
      !(order.nodes.any fun other =>
        other != base && (commonBit order left right other &&
          paint g order.nodes (seed other) base))

theorem best_bases_correct (order : KahnOrder g) :
    BestCommonAncestors g left right (bestBases order left right) := by
  intro base
  simp [bestBases, order.allNodes, two_tip_mask_exact, topological_mask_exact]

end RgitSpec.Dag
