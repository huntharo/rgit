namespace RgitSpec.HistorySearch

def select (predicate : Nat → Bool) (rows : List Nat) (skip limit : Nat) : List Nat :=
  ((rows.filter predicate).drop skip).take limit

theorem rejected_prefix_preserves_page (predicate : Nat → Bool) (rows : List Nat)
    (head skip limit : Nat) (rejected : predicate head = false) :
    select predicate (head :: rows) skip limit = select predicate rows skip limit := by
  simp [select, rejected]

end RgitSpec.HistorySearch
