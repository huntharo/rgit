import RgitSpec

/- Executable examples shared with crates/rgit-kernel/tests/model_bridge.rs.
   Each row uses a fixed input enumeration, with no Rust-produced answers. -/
open RgitSpec

def graph (mask : Nat) : Dag.Graph 4 where
  parents i := (List.finRange 4).filter fun j =>
    decide (i.val < j.val) && mask.testBit (j.val * (j.val - 1) / 2 + i.val)
  rank := Fin.val
  increases := by
    intro i j h
    exact of_decide_eq_true (Bool.and_eq_true _ _ |>.mp (List.mem_filter.mp h).2).1

def order (mask : Nat) : Dag.KahnOrder (graph mask) where
  nodes := [0, 1, 2, 3]
  allNodes := by decide
  childrenFirst := by
    have sorted : ([0, 1, 2, 3] : List (Fin 4)).Pairwise (fun a b => a.val < b.val) := by decide
    apply sorted.imp
    intro a b lt
    exact ⟨Fin.ne_of_lt lt, fun h => Nat.lt_asymm lt ((graph mask).increases b a h)⟩

def showEntry (e : Index.Entry) : String :=
  s!"{e.path.headD 0}{e.stage.val}{if e.mode == 0o100755 then 1 else 0}"

def winner (code : Nat) : Nat :=
  let records : List (Reftable.Record Nat) := [3, 2, 1].filterMap fun update =>
    match code / 3 ^ (update - 1) % 3 with
    | 0 => none
    | 1 => some ⟨[97], update, .direct update none⟩
    | _ => some ⟨[97], update, .tombstone⟩
  match Reftable.lookup [97] (Reftable.winners records) with
  | none => 0
  | some r => 2 * r.update + match r.value with | .tombstone => 1 | _ => 0

def showTarget : WriteLifecycle.Plan.Target → String
  | .index => "I"
  | .detachedHead => "H"
  | .ref _ => "R"

def showOpt : Option Nat → String
  | none => "-"
  | some n => toString n

def showEffect : WriteLifecycle.Plan.Effect Nat → String
  | .preflight => "PF"
  | .installObject o => s!"IO({o})"
  | .requireDurableObject o => s!"RD({o})"
  | .acquireHeadLock => "AH"
  | .readHeadTarget _ req => if req then "RH1" else "RH0"
  | .acquireTargetLock t => s!"AT({showTarget t})"
  | .compareUnderLock t e => s!"CU({showTarget t},{showOpt e})"
  | .writeAndSyncLock t n => s!"WS({showTarget t},{showOpt n})"
  | .confirmLockOwnership t => s!"CO({showTarget t})"
  | .appendAndSyncReflog t o n => s!"AR({showTarget t},{showOpt o},{n})"
  | .appendAndSyncHeadReflogIfMatched o n => s!"AHR({showOpt o},{n})"
  | .renameOwnedLock t => s!"RN({showTarget t})"
  | .syncTargetDirectory t => s!"SD({showTarget t})"
  | .releaseHeadLock => "RLH"

def showPlan (p : Option (List (WriteLifecycle.Plan.Effect Nat))) : String :=
  match p with
  | none => "ERR"
  | some es => String.intercalate "," (es.map showEffect)

def main : IO Unit := do
  let samples := ["", ".", "..", "foo.", "foo ", "foo", ".GiT", "GIT~1", "git~10",
    ".g\u200cit", "git~\ufeff1", "\u200c", "..\u200c", "longname:"]
  let cases := (samples.map fun s => s.toUTF8.data.toList) ++
    (List.range 256).flatMap fun n => [[97, n.toUInt8, 98], [97, n.toUInt8]]
  IO.println ("path " ++ String.join (cases.map fun c =>
    if PathSafety.checkPath [c] then "1" else "0"))
  for m in [0:64] do
    let answers := (List.finRange 4).flatMap fun l => (List.finRange 4).map fun r =>
      (Dag.bestBases (order m) l r).foldl (fun n i => n + 2 ^ i.val) 0
    IO.println s!"dag {m} {String.intercalate " " (answers.map toString)}"
  for m in [0, 1, 2, 4, 6, 8, 10, 12, 14] do
    let mid := ((List.finRange 4).filter fun i => m.testBit i.val).map fun i =>
      Index.Entry.mk [98] i 0o100644
    let rows := [Index.Entry.mk [97] 0 0o100644] ++ mid ++ [Index.Entry.mk [99] 0 0o100644]
    for stage in List.finRange 4 do
      let result := Index.insert ⟨[98], stage, 0o100755⟩ rows
      IO.println s!"index {m} {stage.val} {String.join (result.map showEntry)}"
  let keys := (List.range 33).map fun n =>
    (n % 16 == 0, "refs/heads/".toUTF8.data.toList ++ [(65 + n).toUInt8])
  let lengths := (Reftable.encodeBlock [] keys).map fun p => toString p.2.prefixLength
  IO.println ("block " ++ String.intercalate " " lengths)
  IO.println ("compact " ++ String.join ((List.range 27).map fun n => toString (winner n)))
  let refName := "refs/heads/main".toUTF8.data.toList
  let objSets : List (List (WriteLifecycle.Plan.ObjectAction Nat)) :=
    [[], [.install 1], [.require 2], [.install 1, .require 2]]
  for supp in [false, true] do
    for objs in objSets do
      for exp in [none, some 3] do
        IO.println s!"wplan {supp} I {objs.length} {showOpt exp} {showPlan (WriteLifecycle.Plan.plan supp true objs (.index exp))}"
        for log in [false, true] do
          IO.println s!"wplan {supp} H {objs.length} {showOpt exp} {log} {showPlan (WriteLifecycle.Plan.plan supp true objs (.detachedHead exp 4 log))}"
          for req in [false, true] do
            IO.println s!"wplan {supp} R {objs.length} {showOpt exp} {log} {req} {showPlan (WriteLifecycle.Plan.plan supp true objs (.ref refName exp 4 log req))}"
  for parent in [0, 1, 39, 40, 253, 254, 255] do
    for height in [0, 1, 2, 39, 40, 254, 255] do
      for cap in [0, 1, 40, 255] do
        IO.println s!"pack-slack {parent} {height} {cap} {showOpt (Pack.Forest.crossPathSlack parent height cap 255)}"
  for cmd in [0:256] do
    IO.println s!"pack-insert {cmd} {Pack.Delta.insertOpcode cmd}"
  for offset in [0, 1, 65535, 65536] do
    for raw in [0, 1, 2, 65535, 65536] do
      IO.println s!"pack-copy {offset} {raw} {Pack.Delta.copySpan offset raw 65536}"
