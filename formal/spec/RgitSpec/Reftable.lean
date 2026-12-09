import Std

namespace RgitSpec.Reftable

abbrev Key := List UInt8

def sharedPrefix : Key → Key → Nat
  | a :: as, b :: bs => if a = b then 1 + sharedPrefix as bs else 0
  | _, _ => 0

private theorem shared_prefix_valid (previous key : Key) :
    sharedPrefix previous key ≤ previous.length ∧
    previous.take (sharedPrefix previous key) = key.take (sharedPrefix previous key) := by
  induction previous generalizing key with
  | nil => simp [sharedPrefix]
  | cons a as ih =>
    cases key with
    | nil => simp [sharedPrefix]
    | cons b bs =>
      by_cases same : a = b
      · subst b
        obtain ⟨bound, take⟩ := ih bs
        simp [sharedPrefix, Nat.add_comm 1, bound, take]
      · simp [sharedPrefix, same]

structure EncodedKey where
  prefixLength : Nat
  suffix : Key

def encodeKey (previous key : Key) : EncodedKey :=
  let n := sharedPrefix previous key
  ⟨n, key.drop n⟩

def decodeKey (previous : Key) (encoded : EncodedKey) : Option Key :=
  if encoded.prefixLength ≤ previous.length then
    some (previous.take encoded.prefixLength ++ encoded.suffix)
  else none

theorem prefix_round_trip (previous key : Key) :
    decodeKey previous (encodeKey previous key) = some key := by
  obtain ⟨bound, take⟩ := shared_prefix_valid previous key
  simp [decodeKey, encodeKey, bound, take]

/-- A marked restart resets the previous key. The binary restart offsets are
external to this key-stream model. -/
def encodeBlock (previous : Key) : List (Bool × Key) → List (Bool × EncodedKey)
  | [] => []
  | (restart, key) :: rest =>
    (restart, encodeKey (if restart then [] else previous) key) :: encodeBlock key rest

def decodeBlock (previous : Key) : List (Bool × EncodedKey) → Option (List (Bool × Key))
  | [] => some []
  | (restart, encoded) :: rest => do
    let key ← decodeKey (if restart then [] else previous) encoded
    let tail ← decodeBlock key rest
    pure ((restart, key) :: tail)

theorem block_round_trip (previous : Key) (records : List (Bool × Key)) :
    decodeBlock previous (encodeBlock previous records) = some records := by
  induction records generalizing previous with
  | nil => rfl
  | cons record tail ih =>
    obtain ⟨restart, key⟩ := record
    simp [encodeBlock, decodeBlock, prefix_round_trip, ih]

inductive RefValue (Oid : Type) where
  | direct (id : Oid) (peeled : Option Oid)
  | symbolic (name : Key)
  | tombstone

structure Record (Oid : Type) where
  key : Key
  update : Nat
  value : RefValue Oid

def SortedKeys (records : List (Record Oid)) : Prop :=
  records.Pairwise (fun a b => compare a.key b.key = .lt)

structure Table (Oid : Type) where
  minUpdate : Nat
  maxUpdate : Nat
  records : List (Record Oid)
  rangeValid : minUpdate ≤ maxUpdate
  sorted : SortedKeys records
  bounded : ∀ record ∈ records, minUpdate ≤ record.update ∧ record.update ≤ maxUpdate

/-- The stack is ordered newest first, with disjoint increasing intervals in
publication order. A batch may use one update index for several distinct keys. -/
def MonotoneStack (tables : List (Table Oid)) : Prop :=
  tables.Pairwise (fun newer older => older.maxUpdate < newer.minUpdate)

theorem stacked_updates_monotone {newer older : Table Oid}
    (ordered : MonotoneStack tables) (pair : [newer, older].Sublist tables)
    (recent : a ∈ newer.records) (previous : b ∈ older.records) : b.update < a.update := by
  have ranges := (List.pairwise_cons.mp (ordered.sublist pair)).1 older (by simp)
  exact Nat.lt_of_le_of_lt (older.bounded b previous).2
    (Nat.lt_of_lt_of_le ranges (newer.bounded a recent).1)

def lookup (key : Key) (records : List (Record Oid)) : Option (Record Oid) :=
  records.find? (fun r => r.key == key)

def stackRecords (tables : List (Table Oid)) : List (Record Oid) :=
  tables.flatMap Table.records

/-- Keep the first (newest) record of each key, including tombstones so
compacting a substack cannot resurrect an older entry beneath it. -/
def winners : List (Record Oid) → List (Record Oid)
  | [] => []
  | r :: rest => r :: (winners rest).filter (fun other => other.key != r.key)

def compact (tables : List (Table Oid)) : List (Record Oid) :=
  (winners (stackRecords tables)).mergeSort (fun a b => (compare a.key b.key).isLE)

private theorem winners_unique (records : List (Record Oid)) :
    (winners records).Pairwise (fun a b => a.key ≠ b.key) := by
  induction records with
  | nil => simp [winners]
  | cons r rest ih =>
    apply List.pairwise_cons.mpr
    refine ⟨?_, ih.sublist List.filter_sublist⟩
    intro other mem
    exact Ne.symm (by simpa using (List.mem_filter.mp mem).2)

theorem compact_sorted (tables : List (Table Oid)) : SortedKeys (compact tables) := by
  let le := fun (a b : Record Oid) => (compare a.key b.key).isLE
  have unique := (winners_unique (stackRecords tables)).perm
    (List.mergeSort_perm _ le).symm (fun h => Ne.symm h)
  have sorted := List.pairwise_mergeSort (le := le)
    (fun _ _ _ => Std.TransCmp.isLE_trans)
    (fun a b => by
      change (compare a.key b.key).isLE || (compare b.key a.key).isLE
      rw [Std.OrientedCmp.eq_swap (cmp := compare) (a := b.key) (b := a.key)]
      cases compare a.key b.key <;> decide) (winners (stackRecords tables))
  apply (sorted.and unique).imp
  intro a b ⟨bound, distinct⟩
  change (compare a.key b.key).isLE = true at bound
  cases cmp : compare a.key b.key with
  | lt => rfl
  | gt => simp [cmp] at bound
  | eq => exact False.elim (distinct (Std.LawfulEqOrd.compare_eq_iff_eq.mp cmp))

private theorem lookup_ignore_other_key {records : List (Record Oid)} (different : other ≠ key) :
    lookup key (records.filter (fun r => r.key != other)) = lookup key records := by
  unfold lookup
  rw [List.find?_filter]
  congr 1
  funext r
  by_cases eq : r.key = key
  · simp [eq, different.symm]
  · simp [eq]

private theorem winners_lookup (key : Key) (records : List (Record Oid)) :
    lookup key (winners records) = lookup key records := by
  induction records with
  | nil => rfl
  | cons r rest ih =>
    by_cases same : r.key = key
    · simp [winners, lookup, same]
    · simpa [winners, lookup, same] using
        (lookup_ignore_other_key (records := winners rest) same).trans ih

private theorem unique_lookup {records : List (Record Oid)}
    (unique : records.Pairwise (fun a b => a.key ≠ b.key)) (mem : record ∈ records) :
    lookup record.key records = some record := by
  induction records with
  | nil => simp at mem
  | cons r rest ih =>
    rcases List.mem_cons.mp mem with eq | tail
    · subst r
      simp [lookup]
    · obtain ⟨different, uniqueTail⟩ := List.pairwise_cons.mp unique
      have unsupported := different record tail
      simpa [lookup, unsupported] using ih uniqueTail tail

/-- Compaction preserves every acknowledged value still current for its key,
including deletes, with the original update index intact. -/
theorem compaction_preserves_acknowledged (tables : List (Table Oid)) (key : Key) :
    lookup key (compact tables) = lookup key (stackRecords tables) := by
  let original := winners (stackRecords tables)
  have perm : (compact tables).Perm original := List.mergeSort_perm _ _
  have unique := (winners_unique (stackRecords tables)).perm perm.symm (fun h => Ne.symm h)
  rw [← winners_lookup key (stackRecords tables)]
  change lookup key (compact tables) = lookup key original
  cases found : lookup key original with
  | none =>
    apply List.find?_eq_none.mpr
    intro r member
    exact List.find?_eq_none.mp found r (perm.mem_iff.mp member)
  | some r =>
    have sameKey : r.key = key := beq_iff_eq.mp
      (List.find?_some (p := fun candidate : Record Oid => candidate.key == key) found)
    rw [← sameKey]
    exact unique_lookup unique (perm.mem_iff.mpr (List.mem_of_find?_eq_some found))

private theorem stacked_keys_newest_first {tables : List (Table Oid)}
    (ordered : MonotoneStack tables) :
    (stackRecords tables).Pairwise (fun a b => a.key = b.key → b.update < a.update) := by
  induction tables with
  | nil => simp [stackRecords]
  | cons newer older ih =>
    obtain ⟨ranges, tailOrdered⟩ := List.pairwise_cons.mp ordered
    apply List.pairwise_append.mpr
    refine ⟨newer.sorted.imp ?_, ih tailOrdered, ?_⟩
    · intro a b sorted sameKey
      rw [sameKey, Std.ReflOrd.compare_self] at sorted
      contradiction
    · intro a inNewer b inTail _
      obtain ⟨table, inOlder, inTable⟩ := List.mem_flatMap.mp inTail
      exact Nat.lt_of_le_of_lt (table.bounded b inTable).2
        (Nat.lt_of_lt_of_le (ranges table inOlder) (newer.bounded a inNewer).1)

private theorem lookup_retains_or_supersedes {records : List (Record Oid)}
    (ordered : records.Pairwise (fun a b => a.key = b.key → b.update < a.update))
    (member : record ∈ records) :
    ∃ saved, lookup record.key records = some saved ∧
      (saved = record ∨ record.update < saved.update) := by
  induction records with
  | nil => simp at member
  | cons head tail ih =>
    rcases List.mem_cons.mp member with eq | inTail
    · subst head
      exact ⟨record, by simp [lookup], Or.inl rfl⟩
    · obtain ⟨newer, tailOrdered⟩ := List.pairwise_cons.mp ordered
      by_cases sameKey : head.key = record.key
      · exact ⟨head, by simp [lookup, sameKey], Or.inr (newer record inTail sameKey)⟩
      · obtain ⟨saved, found, kept⟩ := ih tailOrdered inTail
        exact ⟨saved, by simpa [lookup, sameKey] using found, kept⟩

/-- Every acknowledged input record either survives intact or is superseded by
a strictly newer acknowledged record of the same key. -/
theorem compact_retains_or_supersedes {tables : List (Table Oid)}
    (ordered : MonotoneStack tables) (acknowledged : record ∈ stackRecords tables) :
    ∃ saved, lookup record.key (compact tables) = some saved ∧
      (saved = record ∨ record.update < saved.update) := by
  rw [compaction_preserves_acknowledged]
  exact lookup_retains_or_supersedes (stacked_keys_newest_first ordered) acknowledged

end RgitSpec.Reftable
