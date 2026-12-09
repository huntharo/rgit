namespace RgitSpec.RefMigration

/-- The source and destination can use different physical encodings for
the same logical set of refs and ordered reflogs. -/
inductive Phase
  | source | prepared | published | cleaned

def observe (source : Snapshot) (destination : Option Snapshot) : Phase → Option Snapshot
  | .source | .prepared => some source
  | .published | .cleaned => destination

theorem source_selected_before_publish (old : Snapshot) (candidate : Option Snapshot) :
    observe old candidate .source = some old ∧
    observe old candidate .prepared = some old := by
  exact ⟨rfl, rfl⟩

theorem complete_snapshot_at_every_phase (old next : Snapshot) (preserved : next = old)
    (phase : Phase) : observe old (some next) phase = some old := by
  cases phase <;> simp [observe, preserved]

end RgitSpec.RefMigration
