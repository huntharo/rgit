module
prelude
public import Expected
import Anneal.MirSymExec.V2
import Anneal.InitLemmas
import Anneal.NatBitwise
import Init.Omega

namespace Proof

set_option maxRecDepth 4096
set_option maxHeartbeats 4000000

open Trusted.MirAst Trusted.MirSemantics Anneal.MirSymExec.V2 Anneal.MirWp

private abbrev u8Ty := MirTy.int .i8 false

private theorem byteArgument {q : Query} (h : checkArgsMatchV2 q.args [u8Ty] = true) :
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] := by
  have ⟨v, hArgs, hVal⟩ := checkArgsMatchV2_singleton_inv h
  have ⟨⟨w, signed, bits⟩, hv, hw, hs, hWf⟩ := checkValV2_int_inv hVal
  subst v
  cases hw
  cases hs
  have hTruncated : truncateBits .i8 bits = bits := beq_iff_eq.mp hWf
  refine ⟨bits.toNat, ?_, ?_⟩
  · have ht := congrArg BitVec.toNat hTruncated
    change (BitVec.ofNat 128 (bits.toNat % 256)).toNat = bits.toNat at ht
    rw [Anneal.InitLemmas.bv_toNat_ofNat_of_lt (by omega : bits.toNat % 256 < 2 ^ 128)] at ht
    omega
  · rw [hArgs]
    have heq : BitVec.ofNat 128 bits.toNat = bits := by
      cases bits with
      | ofFin fin =>
        exact congrArg BitVec.ofFin (Fin.eq_of_val_eq
          (Anneal.InitLemmas.bv_toNat_ofNat_of_lt fin.isLt))
    rw [Specs.byte, heq]

/-- A key for exactly the four scalar-only return layouts used by this unit. -/
private inductive ReturnKey where
  | flag (b : Bool)
  | word (bits : BitVec 128)
  | byte (bits : BitVec 128)
  | pair (high low : BitVec 128)
  deriving DecidableEq

private def returnKey : MirTy → Val → Option ReturnKey
  | .bool, .bool b => some (.flag b)
  | .int .i8 false, .scalar ⟨.i8, false, bits⟩ => some (.byte bits)
  | .int .i64 false, .scalar ⟨.i64, false, bits⟩ => some (.word bits)
  | .array (.int .i8 false) 2, .array [.scalar ⟨.i8, false, a⟩, .scalar ⟨.i8, false, b⟩] =>
    some (.pair a b)
  | _, _ => none

private theorem keySound {ty : MirTy} {actual expected : Val} {key : ReturnKey}
    (ha : returnKey ty actual = some key) (he : returnKey ty expected = some key)
    (cm : CallerMemory) :
    actual = expected ∧
      refsValidInMem (entryMemoryWithCaller cm) ty actual = true ∧
      spansPairwiseDisjoint (valueAccessSpans (entryMemoryWithCaller cm) ty actual) = true := by
  unfold returnKey at ha he
  split at ha <;> split at he <;> try contradiction
  all_goals cases ha; cases he
  all_goals refine ⟨rfl, ?_, ?_⟩
  all_goals first
    | rfl
    | simp [refsValidInMem, refsValidInMemArray, tyHasHeapHandleV2]
    | simp [valueAccessSpans, refAccessSpans, tyHasNestedHeapHandleV2, spansPairwiseDisjoint]

/-- Discharge only pure value obligations. References and call cuts fail closed. -/
private noncomputable def checkObligations (args : List Val) : List SymObligationV2 → Bool
  | [] => true
  | .checkVal expr ty :: rest =>
    (match expr.eval args with
    | some v => checkValV2 v ty
    | none => false) && checkObligations args rest
  | _ => false

private theorem checkObligationsSound {args : List Val} {mem : MemoryState} :
    ∀ obs, checkObligations args obs = true → symObligationsHoldV2 args mem obs
  | [], _ => True.intro
  | .checkVal expr ty :: rest, h => by
    have hp := Bool.and_eq_true _ _ |>.mp h
    cases hv : expr.eval args with
    | none => rw [hv] at hp; cases hp.1
    | some v =>
      exact ⟨⟨v, hv, by have hc := hp.1; rw [hv] at hc; exact hc⟩,
        checkObligationsSound rest hp.2⟩
  | .refsValid .. :: _, h | .reborrowValid .. :: _, h => by cases h

private noncomputable def checkTree (args : List Val) (expected : Val) : SymTreeV2 → Bool
  | .ret ty expr obs =>
    checkObligations args obs &&
    (match expr.eval args with
    | some actual =>
      match returnKey ty actual, returnKey ty expected with
      | some a, some e => decide (a = e)
      | _, _ => false
    | none => false)
  | .splitBool expr obs no yes =>
    checkObligations args obs &&
    (match expr.eval args with
    | some (.bool false) => checkTree args expected no
    | some (.bool true) => checkTree args expected yes
    | _ => false)
  | .assertGuard expr expectedGuard obs next =>
    checkObligations args obs &&
    (match expr.eval args with
    | some (.bool b) => (b == expectedGuard) && checkTree args expected next
    | _ => false)
  | .cutBlock .. | .cutCall .. => false

private theorem checkTreeSound {p : Program} {q : Query} {expected : Val} :
    ∀ tree, checkTree q.args expected tree = true →
      SymTreeHoldsV2 p q (fun out => out = .returned ⟨expected, q.callerMem⟩)
        (fun _ _ => False) (fun _ _ _ _ _ => False) tree
  | .ret ty expr obs, h => by
    have hp := Bool.and_eq_true _ _ |>.mp h
    refine ⟨checkObligationsSound obs hp.1, ?_⟩
    have hc := hp.2
    split at hc
    next actual hv =>
      split at hc
      next a e ha he =>
        have hk : a = e := of_decide_eq_true hc
        subst e
        have ⟨heq, hr, hd⟩ := keySound ha he q.callerMem
        exact ⟨actual, hv, hr, hd, by rw [heq]⟩
      next => contradiction
    next => contradiction
  | .splitBool expr obs no yes, h => by
    have hp := Bool.and_eq_true _ _ |>.mp h
    refine ⟨checkObligationsSound obs hp.1, ?_⟩
    have hc := hp.2
    split at hc
    next he => exact ⟨false, he, fun _ => checkTreeSound no hc, fun hf => by cases hf⟩
    next he => exact ⟨true, he, (fun hf => Bool.noConfusion hf), fun _ => checkTreeSound yes hc⟩
    next => contradiction
  | .assertGuard expr expectedGuard obs next, h => by
    have hp := Bool.and_eq_true _ _ |>.mp h
    have hc := hp.2
    split at hc
    next b he =>
      have hb := Bool.and_eq_true _ _ |>.mp hc
      have hEq : b = expectedGuard := beq_iff_eq.mp hb.1
      subst b
      exact ⟨checkObligationsSound obs hp.1, he, checkTreeSound next hb.2⟩
    next => contradiction
  | .cutBlock .., h | .cutCall .., h => by cases h

private def allBelow (test : Nat → Bool) : Nat → Bool
  | 0 => true
  | n + 1 => test n && allBelow test n

private theorem allBelowSound (test : Nat → Bool) (n bound : Nat) (h : n < bound) :
    allBelow test bound = true → test n = true := by
  induction bound with
  | zero => omega
  | succ bound ih =>
    intro ht
    have hc := (Bool.and_eq_true _ _).mp ht
    cases Nat.decEq n bound with
    | isTrue eq => rw [eq]; exact hc.1
    | isFalse ne => exact ih (by omega) hc.2

/-- Evaluate the symbolic tree at all 256 bytes in Lean's kernel. -/
private noncomputable def checkBytes (result : Nat → Val) (tree : SymTreeV2) : Bool :=
  allBelow (fun n => checkTree [Specs.byte n] (result n) tree) 256

private theorem byteFunction {id : Nat} {body : Body} {result : Nat → Val} {tree : SymTreeV2}
    (hBody : Trusted.MirSemantics.getElem? Captured.program.bodies id = some body)
    (hAdm : BodyStaticAdmittedV2 Captured.program body = true)
    (hParams : (body.locals.drop 1).take body.argumentCount = [u8Ty])
    (hCount : body.argumentCount = 1)
    (hExec : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 id body) [] = .ok tree)
    (hCert : checkBytes result tree = true) (q : Query) (hValid : ValidEntryArgsV2 body q) :
    WellFormedV2 (entryProgForBody Captured.program id) q ∧
      ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
        Specs.returns (entryProgForBody Captured.program id) q (result n) := by
  have hCheck := hValid.2.1
  rw [hParams] at hCheck
  have ⟨n, hn, hArgs⟩ := byteArgument hCheck
  have hLen : ∀ k, k < body.argumentCount →
      ∃ v, Trusted.MirSemantics.getElem? q.args k = some v := by
    intro k hk
    rw [hCount] at hk
    have hk0 : k = 0 := Nat.eq_zero_of_le_zero (Nat.le_of_lt_succ hk)
    subst k
    exact ⟨Specs.byte n, by rw [hArgs]; rfl⟩
  have hBool : checkTree q.args (result n) tree = true := by
    rw [hArgs]
    exact allBelowSound _ n 256 hn hCert
  have hNoRaw : tyListHasRawPtrV2 ((body.locals.drop 1).take body.argumentCount) = false := by
    rw [hParams]
    rfl
  have h := symExecV2_exact_of_tree hBody hAdm hValid hNoRaw hLen hExec
      (fun _ _ hf => False.elim hf) (fun _ _ _ _ _ hf => False.elim hf)
      (checkTreeSound tree hBool)
  exact ⟨h.1, n, hn, hArgs, h.2⟩

private abbrev u64Ty := MirTy.int .i64 false

private theorem wordArgument {v : Val} (h : checkValV2 v u64Ty = true) :
    ∃ n : Nat, n < 2^64 ∧ v = Specs.word n := by
  have ⟨⟨w, signed, bits⟩, hv, hw, hs, hWf⟩ := checkValV2_int_inv h
  subst v
  cases hw
  cases hs
  have ht := congrArg BitVec.toNat (show truncateBits .i64 bits = bits from beq_iff_eq.mp hWf)
  change (BitVec.ofNat 128 (bits.toNat % 2^64)).toNat = bits.toNat at ht
  rw [Anneal.InitLemmas.bv_toNat_ofNat_of_lt (by omega : bits.toNat % 2^64 < 2^128)] at ht
  refine ⟨bits.toNat, by omega, ?_⟩
  have eq : BitVec.ofNat 128 bits.toNat = bits := bitVec_eq_of_toNat_eq
    (Anneal.InitLemmas.bv_toNat_ofNat_of_lt (by omega : bits.toNat < 2^128))
  rw [Specs.word, eq]

private theorem wordBits {n : Nat} (h : n < 2^64) :
    (BitVec.ofNat 128 n).toNat = n :=
  Anneal.InitLemmas.bv_toNat_ofNat_of_lt (by omega : n < 2^128)

private theorem wordValid {n : Nat} (h : n < 2^64) :
    checkValV2 (Specs.word n) u64Ty = true := by
  exact checkVal_scalar_of_toNat_lt (w := .i64) (s := false) (x := BitVec.ofNat 128 n)
    (by rw [wordBits h]; exact h)

private theorem wordDecode {n : Nat} (h : n < 2^64) :
    decodeScalar ⟨.i64, false, BitVec.ofNat 128 n⟩ = (n : Int) := by
  rw [decodeScalar_unsigned_of_lt (by rw [wordBits h]; exact h), wordBits h]; rfl

-- Abstract interpretation over the comparisons that determine OFS_DELTA.
-- A region represents every input pair with the same three comparisons.
private inductive Rank where
  | lt | eq | gt
  deriving DecidableEq

private def Rank.swap : Rank → Rank
  | .lt => .gt
  | .gt => .lt
  | .eq => .eq

private structure Region where
  positive : Bool
  distanceOffset : Rank
  baseHeader : Rank

private def relation (x y : Nat) : Rank :=
  if x < y then .lt else if x = y then .eq else .gt

private def region (a d : Nat) : Region :=
  ⟨decide (0 < d), relation d a, relation (a - d) 12⟩

private inductive Word where
  | offset | distance | base | zero | header
  deriving DecidableEq

private def number (a d : Nat) : Word → Nat
  | .offset => a
  | .distance => d
  | .base => a - d
  | .zero => 0
  | .header => 12

private theorem bounded {a d : Nat} (ha : a < 2^64) (hd : d < 2^64) (w : Word) :
    number a d w < 2^64 := by
  cases w <;> simp only [number] <;> omega

-- Only recognize subtraction when the region proves it cannot underflow.
private def readWord (r : Region) : SymValV2 → Option Word
  | .arg 0 => some .offset
  | .arg 1 => some .distance
  | .conc (.scalar ⟨.i64, false, bits⟩) =>
    if bits = 0 then some .zero else if bits = 12 then some .header else none
  | .binOp .sub (.arg 0) (.arg 1) | .binOp .subUnchecked (.arg 0) (.arg 1) =>
    if r.distanceOffset = .gt then none else some .base
  | _ => none

private theorem noWrap {a d : Nat} (fit : relation d a ≠ .gt) : d ≤ a := by
  cases (inferInstance : Decidable (d ≤ a)) with
  | isTrue h => exact h
  | isFalse h =>
    simp [relation, show ¬ d < a by omega, show d ≠ a by omega] at fit

private theorem readWord_sound {a d : Nat} (ha : a < 2^64) (hd : d < 2^64)
    {v : SymValV2} {w : Word} (h : readWord (region a d) v = some w) :
    v.eval [Specs.word a, Specs.word d] = some (Specs.word (number a d w)) := by
  unfold readWord at h
  split at h
  · cases h; rfl
  · cases h; rfl
  · split at h
    · rename_i e; subst e; cases h; rfl
    · split at h
      · rename_i e; subst e; cases h; rfl
      · contradiction
  · split at h
    · contradiction
    · rename_i fit
      cases h
      have le : d ≤ a := noWrap fit
      change valBinOp? .sub (Specs.word a) (Specs.word d) = some (Specs.word (a-d))
      unfold valBinOp? Specs.word
      rw [evalBinOp_sub_unsigned_eq .i64 (by rw [wordBits ha]; exact ha)
        (by rw [wordBits hd]; exact hd), wordBits ha, wordBits hd]
      have eq : Nat.mod (a + (intWidthModulus .i64 - d)) (intWidthModulus .i64) = a - d := by
        change (a + (2^64 - d)) % 2^64 = a - d
        omega
      rw [eq]
  · split at h
    · contradiction
    · rename_i fit
      cases h
      have le : d ≤ a := noWrap fit
      change valBinOp? .subUnchecked (Specs.word a) (Specs.word d) = some (Specs.word (a-d))
      unfold valBinOp? Specs.word
      rw [evalBinOp_subUnchecked_unsigned_of_le .i64 (by rw [wordBits ha]; exact ha)
        (by rw [wordBits hd]; exact hd) (by rw [wordBits hd, wordBits ha]; exact le),
        wordBits ha, wordBits hd]
  · contradiction

private def relative (r : Region) : Word → Word → Option Rank
  | .distance, .zero => some (if r.positive then .gt else .eq)
  | .zero, .distance => some (if r.positive then .lt else .eq)
  | .distance, .offset => some r.distanceOffset
  | .offset, .distance => some r.distanceOffset.swap
  | .base, .header => some r.baseHeader
  | .header, .base => some r.baseHeader.swap
  | _, _ => none

private theorem relation_swap (x y : Nat) : relation y x = (relation x y).swap := by
  cases (inferInstance : Decidable (x < y)) with
  | isTrue h => simp [relation, h, show ¬ y < x by omega, show y ≠ x by omega, Rank.swap]
  | isFalse h =>
    cases Nat.decEq x y with
    | isTrue eq => subst x; simp [relation, Rank.swap]
    | isFalse ne => simp [relation, h, ne, show y < x by omega, Rank.swap]

private theorem rankLt (x y : Nat) : relation x y = .lt ↔ x < y := by
  unfold relation
  split <;> simp_all <;> split <;> simp_all

private theorem rankGt (x y : Nat) : relation x y = .gt ↔ y < x := by
  rw [← rankLt, relation_swap y x]
  cases relation y x <;> decide

private theorem rankEq (x y : Nat) : relation x y = .eq ↔ x = y := by
  unfold relation
  split
  · rename_i lt
    simp [Nat.ne_of_lt lt]
  · split <;> simp_all

private theorem relative_sound {a d : Nat} {x y : Word} {o : Rank}
    (h : relative (region a d) x y = some o) :
    relation (number a d x) (number a d y) = o := by
  unfold relative at h
  split at h <;> try contradiction
  all_goals cases h; first | rfl | exact relation_swap _ _ | skip
  all_goals cases d <;> simp [number, region, relation]

private def compareOp (op : BinOp) (o : Rank) : Option Bool :=
  match op with
  | .lt => some (decide (o = .lt))
  | .le => some (decide (o ≠ .gt))
  | .gt => some (decide (o = .gt))
  | .ge => some (decide (o ≠ .lt))
  | .eq => some (decide (o = .eq))
  | .ne => some (decide (o ≠ .eq))
  | _ => none

private theorem compareOp_sound {x y : Nat} (hx : x < 2^64) (hy : y < 2^64)
    {op : BinOp} {b : Bool} (h : compareOp op (relation x y) = some b) :
    valBinOp? op (Specs.word x) (Specs.word y) = some (.bool b) := by
  unfold compareOp at h
  split at h <;> try contradiction
  all_goals
    cases h
    simp only [valBinOp?, Specs.word, evalBinOp, BinOp.isShift, IntWidth.beq,
      wordDecode hx, wordDecode hy]
    cases (inferInstance : Decidable (x < y)) with
    | isTrue h => simp [relation, h] <;> omega
    | isFalse h =>
      cases Nat.decEq x y with
      | isTrue eq => subst x; simp [relation]
      | isFalse ne => simp [relation, h, ne] <;> omega

private def expectedWord (r : Region) : Word :=
  if r.positive && decide (r.distanceOffset ≠ .gt) && decide (r.baseHeader ≠ .lt)
  then .base else .zero

private theorem expectedWord_sound (a d : Nat) :
    Specs.word (number a d (expectedWord (region a d))) = Specs.deltaBase a d := by
  have fit : relation d a ≠ .gt ↔ d ≤ a := by
    constructor
    · exact noWrap
    · intro le
      cases Nat.decEq d a with
      | isTrue e => subst d; simp [relation]
      | isFalse n => simp [relation, show d < a by omega]
  have enough : relation (a-d) 12 ≠ .lt ↔ 12 ≤ a - d := by
    rw [ne_eq, rankLt, Nat.not_lt]
  unfold Specs.deltaBase expectedWord
  simp only [region, Bool.and_eq_true, decide_eq_true_eq, fit, enough]
  split <;> split <;> first | rfl | exact False.elim (by
      simp only [Decidable.not_and_iff_or_not, Nat.not_lt] at *
      omega)

-- A region supplies a vocabulary for scalar values and the comparisons
-- known on that region. The traversal has no knowledge of block numbers,
-- temporary locals, comparison direction or branch order.
private structure WordModel (W : Type) where
  read : SymValV2 → Option W
  order : W → W → Option Rank
  result : W

private structure Models {W : Type} (r : WordModel W) (args : List Val)
    (value : W → Nat) (expected : Val) : Prop where
  bounded : ∀ w, value w < 2^64
  read : ∀ {v w}, r.read v = some w →
    v.eval args = some (Specs.word (value w))
  order : ∀ {x y o}, r.order x y = some o → relation (value x) (value y) = o
  result : Specs.word (value r.result) = expected

section
variable {W : Type} {args : List Val} {value : W → Nat} {expected : Val} {model : WordModel W}

private def guardValue (r : WordModel W) : SymValV2 → Option Bool
  | .binOp op l v =>
    match r.read l, r.read v with
    | some x, some y =>
      match r.order x y with
      | some o => compareOp op o
      | none => none
    | _, _ => none
  | _ => none

private theorem guardValue_sound (sound : Models model args value expected)
    {v : SymValV2} {b : Bool} (h : guardValue model v = some b) :
    v.eval args = some (.bool b) := by
  unfold guardValue at h
  split at h
  · split at h
    · rename_i x y hx hy
      split at h
      · rename_i o ho
        rw [SymValV2.eval_binOp, sound.read hx, sound.read hy]
        rw [← sound.order ho] at h
        exact compareOp_sound (sound.bounded x) (sound.bounded y) h
      · contradiction
    · contradiction
  · contradiction

private def validValue (r : WordModel W) (v : SymValV2) : MirTy → Bool
  | .int .i64 false => (r.read v).isSome
  | .bool => (guardValue r v).isSome
  | _ => false

private def validObs (r : WordModel W) : List SymObligationV2 → Bool
  | [] => true
  | .checkVal v ty :: rest => validValue r v ty && validObs r rest
  | _ => false

private theorem validObs_sound (sound : Models model args value expected) :
    ∀ obs, validObs model obs = true →
      checkObligations args obs = true
  | [], _ => rfl
  | .checkVal v ty :: rest, h => by
    have ⟨hv, hr⟩ := (Bool.and_eq_true _ _).mp h
    rw [checkObligations, validObs_sound sound rest hr, Bool.and_true]
    unfold validValue at hv
    split at hv
    · cases hw : model.read v with
      | none => rw [hw] at hv; cases hv
      | some w =>
        rw [sound.read hw]
        exact wordValid (sound.bounded w)
    · cases hb : guardValue model v with
      | none => rw [hb] at hv; cases hv
      | some b => rw [guardValue_sound sound hb]; rfl
    · contradiction
  | .refsValid .. :: _, h | .reborrowValid .. :: _, h => by cases h

-- Trace the actual branch taken in each region. Every assignment obligation
-- is checked, including copies through temporary locals in pre-optimization MIR.
variable [DecidableEq W]

private def returnWord (r : WordModel W) (v : SymValV2) : MirTy → Bool
  | .int .i64 false => decide (r.read v = some r.result)
  | _ => false

private def checkRegion (r : WordModel W) : SymTreeV2 → Bool
  | .ret ty v obs => validObs r obs && returnWord r v ty
  | .splitBool v obs no yes =>
    validObs r obs && match guardValue r v with
      | some false => checkRegion r no
      | some true => checkRegion r yes
      | none => false
  | _ => false

private theorem checkRegion_sound (sound : Models model args value expected) :
    ∀ t, checkRegion model t = true →
      checkTree args expected t = true
  | .ret ty v obs, h => by
    have ⟨ho, he⟩ := (Bool.and_eq_true _ _).mp h
    unfold returnWord at he
    split at he
    · rw [checkTree, validObs_sound sound obs ho, Bool.true_and,
        sound.read (of_decide_eq_true he), ← sound.result]
      unfold Specs.word
      exact decide_eq_true rfl
    · contradiction
  | .splitBool v obs no yes, h => by
    have ⟨ho, hg⟩ := (Bool.and_eq_true _ _).mp h
    rw [checkTree, validObs_sound sound obs ho, Bool.true_and]
    cases hb : guardValue model v with
    | none => rw [hb] at hg; cases hg
    | some b =>
      rw [guardValue_sound sound hb]
      rw [hb] at hg
      cases b with
      | false => exact checkRegion_sound sound no hg
      | true => exact checkRegion_sound sound yes hg
  | .assertGuard .., h | .cutBlock .., h | .cutCall .., h => by cases h

end

private def deltaModel (r : Region) : WordModel Word :=
  ⟨readWord r, relative r, expectedWord r⟩

private def everyRank (p : Rank → Bool) : Bool := p .lt && p .eq && p .gt

private theorem everyRank_sound {p : Rank → Bool} (h : everyRank p = true)
    (o : Rank) : p o = true := by
  have ⟨h₁, h₂⟩ := (Bool.and_eq_true _ _).mp h
  have ⟨l, e⟩ := (Bool.and_eq_true _ _).mp h₁
  cases o
  · exact l
  · exact e
  · exact h₂

-- Cover the full product, including unreachable combinations. The soundness
-- proof below instantiates it with the region of the actual query.
private def checkDeltaTree (tree : SymTreeV2) : Bool :=
  everyRank fun order => everyRank fun gap =>
    checkRegion (deltaModel ⟨false, order, gap⟩) tree &&
    checkRegion (deltaModel ⟨true, order, gap⟩) tree

private theorem checkDeltaTree_sound {tree : SymTreeV2} (cert : checkDeltaTree tree = true)
    (a d : Nat) (ha : a < 2^64) (hd : d < 2^64) :
    checkTree [Specs.word a, Specs.word d] (Specs.deltaBase a d) tree = true := by
  have sound : Models (deltaModel (region a d)) [Specs.word a, Specs.word d] (number a d) (Specs.deltaBase a d) :=
    ⟨bounded ha hd, fun h => readWord_sound ha hd h, fun h => relative_sound h,
      expectedWord_sound a d⟩
  apply checkRegion_sound sound
  have all (r : Region) : checkRegion (deltaModel r) tree = true := by
    cases r with
    | mk positive order gap =>
      unfold checkDeltaTree at cert
      have h := everyRank_sound (everyRank_sound cert order) gap
      cases positive
      · exact ((Bool.and_eq_true _ _).mp h).1
      · exact ((Bool.and_eq_true _ _).mp h).2
  exact all _

-- Read arithmetic bottom-up. Intermediate words have the machine's modular
-- semantics. The region proofs below establish exact mathematical results.
private inductive DigitWord where
  | input | raw | literal (n : Nat) | payload
  | biased | scaled | appended
  | tens | decimal
  | limit | placed
  deriving DecidableEq

private def digitValue (a b : Nat) : DigitWord → Nat
  | .input => a
  | .raw => b
  | .literal n => n % 2^64
  | .payload => b % 128
  | .biased => (a + 1) % 2^64
  | .scaled => ((a + 1) % 2^64 * 128) % 2^64
  | .appended => (((a + 1) % 2^64 * 128) % 2^64 + b % 128) % 2^64
  | .limit => (2^64 - 1) / 2^(a % 64)
  | .tens => (a * 10) % 2^64
  | .decimal => ((a * 10) % 2^64 + b) % 2^64
  | .placed => (b % 128 * 2^(a % 64)) % 2^64

private theorem digitBound {a b : Nat} (ha : a < 2^64) (hb : b < 2^64) (w : DigitWord) :
    digitValue a b w < 2^64 := by
  cases w <;> simp only [digitValue] <;> first
    | exact Nat.mod_lt _ (Nat.two_pow_pos 64)
    | exact Nat.lt_of_le_of_lt (Nat.div_le_self _ _) (by decide)
    | omega

private def digitOp : BinOp → DigitWord → DigitWord → Option DigitWord
  | .bitAnd, .raw, .literal 127 => some .payload
  | .add, .input, .literal 1 => some .biased
  | .mul, .biased, .literal 128 => some .scaled
  | .add, .scaled, .payload => some .appended
  | .mul, .input, .literal 10 => some .tens
  | .add, .tens, .raw => some .decimal
  | .shr, .literal n, .input => if n = 2^64 - 1 then some .limit else none
  | .shl, .payload, .input => some .placed
  | _, _, _ => none

private theorem digitOp_sound {a b : Nat} (ha : a < 2^64) (hb : b < 2^64)
    {op : BinOp} {x y z : DigitWord} (h : digitOp op x y = some z) :
    valBinOp? op (Specs.word (digitValue a b x)) (Specs.word (digitValue a b y)) =
      some (Specs.word (digitValue a b z)) := by
  have fits (w : DigitWord) : (BitVec.ofNat 128 (digitValue a b w)).toNat < intWidthModulus .i64 :=
    by rw [wordBits (digitBound ha hb w)]; exact digitBound ha hb w
  unfold digitOp at h
  split at h
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_bitAnd_eq .i64 false _ _ (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    have mask : Nat.land (digitValue a b .raw) (digitValue a b (.literal 127)) = b % 128 :=
      Anneal.NatBitwise.land_two_pow_sub_one_eq_mod b 7
    rw [mask, truncateBits_of_toNat_lt (by rw [wordBits (by omega)]; exact digitBound ha hb .payload)]
    rfl
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_add_unsigned_eq .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    rfl
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_mul_unsigned_eq .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    rfl
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_add_unsigned_eq .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    rfl
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_mul_unsigned_eq .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    rfl
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_add_unsigned_eq .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _)]
    rfl
  · split at h
    · rename_i eq
      subst eq
      cases h
      unfold valBinOp? Specs.word
      rw [evalBinOp_shr_unsigned_eq .i64 .i64 (fits _) (fits _),
          wordBits (digitBound ha hb _), wordBits (digitBound ha hb _),
          Nat.shiftRight_eq', Nat.shiftRight_eq_div_pow]
      rfl
    · contradiction
  · cases h
    unfold valBinOp? Specs.word
    rw [evalBinOp_shl_unsigned_eq .i64 .i64 (fits _) (fits _),
        wordBits (digitBound ha hb _), wordBits (digitBound ha hb _),
        Nat.shiftLeft_eq', Nat.shiftLeft_eq]
    rfl
  · contradiction

-- The same bottom-up reader handles any number of word arguments.
-- Each application supplies its vocabulary and proves each recognized step.
private structure Arithmetic (W : Type) where
  arg : Nat → Option W
  literal : Nat → W
  step : BinOp → W → W → Option W

private def readArithmetic {W : Type} (ops : Arithmetic W) : SymValV2 → Option W
  | .arg n => ops.arg n
  | .conc (.scalar ⟨.i64, false, bits⟩) =>
    if bits.toNat < 2^64 then some (ops.literal bits.toNat) else none
  | .binOp op l r =>
    match readArithmetic ops l, readArithmetic ops r with
    | some x, some y => ops.step op x y
    | _, _ => none
  | _ => none

private theorem readArithmetic_sound {W : Type} {args : List Val} {ops : Arithmetic W}
    {value : W → Nat}
    (arg : ∀ i w, ops.arg i = some w →
      (SymValV2.arg i).eval args = some (Specs.word (value w)))
    (lit : ∀ n, n < 2^64 → value (ops.literal n) = n)
    (step : ∀ {op x y z}, ops.step op x y = some z →
      valBinOp? op (Specs.word (value x)) (Specs.word (value y)) = some (Specs.word (value z))) :
    ∀ v w, readArithmetic ops v = some w → v.eval args = some (Specs.word (value w))
  | .arg i, w, h => arg i w h
  | .conc c, _, h => by
    unfold readArithmetic at h
    split at h <;> try contradiction
    rename_i bits eq
    cases eq
    split at h
    · rename_i lt
      cases h
      have eq : BitVec.ofNat 128 bits.toNat = bits := bitVec_eq_of_toNat_eq (wordBits lt)
      rw [SymValV2.eval_conc, lit _ lt, Specs.word, eq]
    · contradiction
  | .binOp op l r, w, h => by
    rw [readArithmetic] at h
    split at h
    · rename_i x y hx hy
      rw [SymValV2.eval_binOp, readArithmetic_sound arg lit step l x hx,
          readArithmetic_sound arg lit step r y hy]
      exact step h
    · contradiction
  | .boolNot .., _, h | .unOp .., _, h | .intCast .., _, h
  | .projField .., _, h | .projIndex .., _, h | .intToLeBytes .., _, h
  | .intFromLeBytes .., _, h | .tuple .., _, h | .array .., _, h => by cases h

private def digitOps : Arithmetic DigitWord :=
  ⟨(fun | 0 => some .input | 1 => some .raw | _ => none), .literal, digitOp⟩

private abbrev readDigit := readArithmetic digitOps

private theorem readDigit_sound {a b : Nat} (ha : a < 2^64) (hb : b < 2^64) :
    ∀ v w, readDigit v = some w →
      v.eval [Specs.word a, Specs.word b] = some (Specs.word (digitValue a b w)) := by
  apply readArithmetic_sound
  · intro i w h
    match i with
    | 0 | 1 => cases h; rfl
    | _ + 2 => cases h
  · exact fun _ lt => Nat.mod_eq_of_lt lt
  · exact fun h => digitOp_sound ha hb h

-- Compare the digit with both the decimal ceiling and the last available
-- units digit. The prefix comparison decides which bound is active.
private def decimalOrder (digit room last : Rank) : DigitWord → DigitWord → Option Rank
  | .raw, .literal 9 => some digit
  | .literal 9, .raw => some digit.swap
  | .input, .literal n => if n = (2^64 - 1) / 10 then some room else none
  | .literal n, .input => if n = (2^64 - 1) / 10 then some room.swap else none
  | .raw, .literal 5 => some last
  | .literal 5, .raw => some last.swap
  | _, _ => none

private def decimalModel (digit room last : Rank) : WordModel DigitWord :=
  ⟨readDigit, decimalOrder digit room last,
    if digit ≠ .gt ∧ (room = .lt ∨ (room = .eq ∧ last ≠ .gt)) then .decimal else .literal 0⟩

private def checkDecimalTree (tree : SymTreeV2) : Bool :=
  everyRank fun digit => everyRank fun room => everyRank fun last =>
    checkRegion (decimalModel digit room last) tree

private theorem checkDecimalTree_sound {tree : SymTreeV2} (cert : checkDecimalTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.decimalStep a b) tree = true := by
  let digit := relation b 9
  let room := relation a ((2^64 - 1) / 10)
  let last := relation b 5
  apply checkRegion_sound (value := digitValue a b) _ tree
    (everyRank_sound (everyRank_sound (everyRank_sound cert digit) room) last)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change decimalOrder digit room last x y = some o at h
    unfold decimalOrder at h
    split at h <;> try contradiction
    all_goals try split at h <;> try contradiction
    all_goals
      try rename_i eq; subst eq
      cases h
      first | rfl | exact relation_swap _ _
  · simp only [decimalModel, digit, room, last, ne_eq, rankGt, rankLt, rankEq, Specs.decimalStep]
    split <;> split <;> first
      | rfl
      | congr 1 <;> simp only [digitValue, Decidable.not_and_iff_or_not, not_or, Nat.not_lt] at *
        all_goals omega

-- All 128 payloads fit up to prefix 2^57 - 2. At the next prefix even
-- a zero payload overflows, so one comparison suffices for all raw words.
private def offsetOrder (rank : Rank) : DigitWord → DigitWord → Option Rank
  | .input, .literal n => if n = 2^57 - 1 then some rank else none
  | .literal n, .input => if n = 2^57 - 1 then some rank.swap else none
  | _, _ => none

private def offsetModel (rank : Rank) : WordModel DigitWord :=
  ⟨readDigit, offsetOrder rank, if rank = .lt then .appended else .literal 0⟩

private def checkOffsetTree (tree : SymTreeV2) : Bool :=
  everyRank fun r => checkRegion (offsetModel r) tree

private theorem checkOffsetTree_sound {tree : SymTreeV2} (cert : checkOffsetTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.offsetDigit a b) tree = true := by
  let r := relation a (2^57 - 1)
  apply checkRegion_sound (value := digitValue a b) _ tree (everyRank_sound cert r)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change offsetOrder r x y = some o at h
    unfold offsetOrder at h
    split at h <;> try contradiction
    all_goals
      split at h <;> try contradiction
      rename_i eq
      subst eq
      cases h
      first | rfl | exact relation_swap _ _
  · have lt : r = .lt ↔ a < 2^57 - 1 := by
      unfold r relation
      split <;> simp_all <;> split <;> simp_all
    simp only [offsetModel, lt, Specs.offsetDigit]
    split <;> split <;> simp only [digitValue] <;> first | rfl | congr 1 <;> omega

-- The machine masks shift counts. The first comparison rejects out-of-range
-- counts independently of the payload, including zero. The second compares
-- the payload to the largest value that survives the shift.
private def sizeOrder (shift fit : Rank) : DigitWord → DigitWord → Option Rank
  | .input, .literal 64 => some shift
  | .literal 64, .input => some shift.swap
  | .payload, .limit => some fit
  | .limit, .payload => some fit.swap
  | _, _ => none

private def sizeModel (shift fit : Rank) : WordModel DigitWord :=
  ⟨readDigit, sizeOrder shift fit,
    if shift = .lt ∧ fit ≠ .gt then .placed else .literal (2^64 - 1)⟩

private def checkSizeTree (tree : SymTreeV2) : Bool :=
  everyRank fun s => everyRank fun f => checkRegion (sizeModel s f) tree

private theorem checkSizeTree_sound {tree : SymTreeV2} (cert : checkSizeTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.sizeDigit a b) tree = true := by
  let s := relation a 64
  let f := relation (b % 128) ((2^64 - 1) / 2^(a % 64))
  apply checkRegion_sound (value := digitValue a b) _ tree
    (everyRank_sound (everyRank_sound cert s) f)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change sizeOrder s f x y = some o at h
    unfold sizeOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · have safe : s = .lt ∧ f ≠ .gt ↔ a < 64 ∧ b % 128 * 2^a < 2^64 := by
      have lt : s = .lt ↔ a < 64 := by
        unfold s relation
        split <;> simp_all <;> split <;> simp_all
      rw [lt]
      apply and_congr_right
      intro h
      unfold f
      rw [Nat.mod_eq_of_lt h]
      have bound := Nat.le_div_iff_mul_le (x := b % 128) (y := 2^64 - 1) (Nat.two_pow_pos a)
      rw [ne_eq, rankGt, Nat.not_lt, bound]
      constructor <;> intro h <;> omega
    simp only [sizeModel, safe, Specs.sizeDigit]
    split
    · rename_i good
      rw [digitValue, Nat.mod_eq_of_lt good.1, Nat.mod_eq_of_lt good.2]
    · rfl

-- Field arithmetic shared by the four-digit packet and two-word restart
-- table. The decoder recognizes operations, not locals or basic blocks.
private inductive Field where
  | a | b | c | d | literal (n : Nat)
  | ab | abc | digits | high | middle | low | pair | triple | length
  | offsets | trailer
  deriving DecidableEq

private def fieldValue (a b c d : Nat) : Field → Nat
  | .a => a
  | .b => b
  | .c => c
  | .d => d
  | .literal n => n % 2^64
  | .ab => Nat.lor a b
  | .abc => Nat.lor (Nat.lor a b) c
  | .digits => Nat.lor (Nat.lor (Nat.lor a b) c) d
  | .high => (a * 4096) % 2^64
  | .middle => (b * 256) % 2^64
  | .low => (c * 16) % 2^64
  | .pair => ((a * 4096) % 2^64 + (b * 256) % 2^64) % 2^64
  | .triple => (((a * 4096) % 2^64 + (b * 256) % 2^64) % 2^64 + (c * 16) % 2^64) % 2^64
  | .length => ((((a * 4096) % 2^64 + (b * 256) % 2^64) % 2^64 + (c * 16) % 2^64) % 2^64 + d) % 2^64
  | .offsets => (b * 3) % 2^64
  | .trailer => ((b * 3) % 2^64 + 2) % 2^64

private theorem fieldBound {a b c d : Nat} (ha : a < 2^64) (hb : b < 2^64)
    (hc : c < 2^64) (hd : d < 2^64) (w : Field) : fieldValue a b c d w < 2^64 := by
  have ab := Anneal.NatBitwise.lor_lt_two_pow ha hb
  have abc := Anneal.NatBitwise.lor_lt_two_pow ab hc
  have digits := Anneal.NatBitwise.lor_lt_two_pow abc hd
  cases w <;> simp only [fieldValue] <;> first
    | assumption
    | exact Nat.mod_lt _ (Nat.two_pow_pos 64)

private def fieldOp : BinOp → Field → Field → Option Field
  | .bitOr, .a, .b => some .ab
  | .bitOr, .ab, .c => some .abc
  | .bitOr, .abc, .d => some .digits
  | .mul, .a, .literal 4096 => some .high
  | .mul, .b, .literal 256 => some .middle
  | .mul, .c, .literal 16 => some .low
  | .add, .high, .middle => some .pair
  | .add, .pair, .low => some .triple
  | .add, .triple, .d => some .length
  | .mul, .b, .literal 3 => some .offsets
  | .add, .offsets, .literal 2 => some .trailer
  | _, _, _ => none

private theorem fieldOp_sound {a b c d : Nat} (ha : a < 2^64) (hb : b < 2^64)
    (hc : c < 2^64) (hd : d < 2^64) {op : BinOp} {x y z : Field}
    (h : fieldOp op x y = some z) :
    valBinOp? op (Specs.word (fieldValue a b c d x)) (Specs.word (fieldValue a b c d y)) =
      some (Specs.word (fieldValue a b c d z)) := by
  have bound := fieldBound ha hb hc hd
  have fits (w : Field) : (BitVec.ofNat 128 (fieldValue a b c d w)).toNat < intWidthModulus .i64 :=
    by rw [wordBits (bound w)]; exact bound w
  unfold fieldOp at h
  split at h <;> try contradiction
  all_goals
    cases h
    unfold valBinOp? Specs.word
    first
    | rw [evalBinOp_mul_unsigned_eq .i64 (fits _) (fits _)]
    | rw [evalBinOp_add_unsigned_eq .i64 (fits _) (fits _)]
    | rw [evalBinOp_bitOr_eq .i64 false _ _ (fits _) (fits _)]
    rw [wordBits (bound _), wordBits (bound _)]
    try rfl
  all_goals
    rw [truncateBits_of_toNat_lt (by
      first | exact fits .ab | exact fits .abc | exact fits .digits)]
    rfl

private def fieldOps (four : Bool) : Arithmetic Field :=
  ⟨(fun | 0 => some .a | 1 => some .b
        | 2 => if four then some .c else none
        | 3 => if four then some .d else none
        | _ => none), .literal, fieldOp⟩

private theorem readField_sound {a b c d : Nat} (ha : a < 2^64) (hb : b < 2^64)
    (hc : c < 2^64) (hd : d < 2^64) (four : Bool) :
    ∀ v w, readArithmetic (fieldOps four) v = some w →
      v.eval (if four then [Specs.word a, Specs.word b, Specs.word c, Specs.word d]
              else [Specs.word a, Specs.word b]) = some (Specs.word (fieldValue a b c d w)) := by
  apply readArithmetic_sound
  · intro i w h
    cases four <;> match i with
    | 0 | 1 | 2 | 3 => cases h <;> rfl
    | _ + 4 => cases h
  · exact fun _ lt => Nat.mod_eq_of_lt lt
  · exact fun h => fieldOp_sound ha hb hc hd h

private def restartOrder (positive width space : Rank) : Field → Field → Option Rank
  | .b, .literal 0 => some positive
  | .literal 0, .b => some positive.swap
  | .b, .literal 65535 => some width
  | .literal 65535, .b => some width.swap
  | .trailer, .a => some space
  | .a, .trailer => some space.swap
  | _, _ => none

private def restartModel (positive width space : Rank) : WordModel Field :=
  ⟨readArithmetic (fieldOps false), restartOrder positive width space,
    if positive = .gt ∧ width ≠ .gt ∧ space = .lt then .trailer else .literal 0⟩

private def checkRestartTree (tree : SymTreeV2) : Bool :=
  everyRank fun p => everyRank fun w => everyRank fun s =>
    checkRegion (restartModel p w s) tree

private theorem checkRestartTree_sound {tree : SymTreeV2} (cert : checkRestartTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.restartBytes a b) tree = true := by
  let p := relation b 0
  let w := relation b 65535
  let s := relation (fieldValue a b 0 0 .trailer) a
  apply checkRegion_sound (value := fieldValue a b 0 0) _ tree
    (everyRank_sound (everyRank_sound (everyRank_sound cert p) w) s)
  refine ⟨fieldBound ha hb (by decide) (by decide),
    fun h => readField_sound ha hb (by decide : 0 < 2^64) (by decide : 0 < 2^64) false _ _ h, ?_, ?_⟩
  · intro x y o h
    change restartOrder p w s x y = some o at h
    unfold restartOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · have trailer : fieldValue a b 0 0 .trailer = ((b * 3) % 2^64 + 2) % 2^64 := rfl
    simp only [restartModel, p, w, s, rankGt, rankLt, ne_eq, Specs.restartBytes, trailer]
    split <;> split <;>
      simp only [fieldValue, Decidable.not_and_iff_or_not, Nat.not_lt] at * <;>
      first | rfl | congr 1 <;> omega

private theorem orFits (x y : Nat) : Nat.lor x y < 16 ↔ x < 16 ∧ y < 16 := by
  constructor
  · intro h
    have := Anneal.NatBitwise.lor_add_land x y
    have := Anneal.NatBitwise.land_le_left x y
    have := Anneal.NatBitwise.land_le_right x y
    constructor <;> omega
  · intro h
    exact Anneal.NatBitwise.lor_lt_two_pow (w := 4) h.1 h.2

private def packetOrder (digits limit : Rank) : Field → Field → Option Rank
  | .digits, .literal 16 => some digits
  | .literal 16, .digits => some digits.swap
  | .length, .literal 65520 => some limit
  | .literal 65520, .length => some limit.swap
  | _, _ => none

private def packetModel (digits limit : Rank) : WordModel Field :=
  ⟨readArithmetic (fieldOps true), packetOrder digits limit,
    if digits = .lt then (if limit = .gt then .literal 3 else .length)
    else .literal (2^64 - 1)⟩

private def checkPacketTree (tree : SymTreeV2) : Bool :=
  everyRank fun d => everyRank fun l => checkRegion (packetModel d l) tree

private theorem checkPacketTree_sound {tree : SymTreeV2} (cert : checkPacketTree tree = true)
    (a b c d : Nat) (ha : a < 2^64) (hb : b < 2^64) (hc : c < 2^64) (hd : d < 2^64) :
    checkTree [Specs.word a, Specs.word b, Specs.word c, Specs.word d]
      (Specs.packetLength a b c d) tree = true := by
  let digits := relation (fieldValue a b c d .digits) 16
  let limit := relation (fieldValue a b c d .length) 65520
  apply checkRegion_sound (value := fieldValue a b c d) _ tree
    (everyRank_sound (everyRank_sound cert digits) limit)
  refine ⟨fieldBound ha hb hc hd, fun h => readField_sound ha hb hc hd true _ _ h, ?_, ?_⟩
  · intro x y o h
    change packetOrder digits limit x y = some o at h
    unfold packetOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · have valid : digits = .lt ↔ a < 16 ∧ b < 16 ∧ c < 16 ∧ d < 16 := by
      simp only [digits, rankLt, fieldValue, orFits, and_assoc]
    simp only [packetModel, valid, limit, rankGt, Specs.packetLength]
    split
    · split <;> split <;>
        simp only [fieldValue, Decidable.not_and_iff_or_not, not_or, Nat.not_lt] at * <;>
        first | rfl | congr 1 <;> omega
    · rfl

-- These codecs check a ≤ cap ≤ limit, then b ≤ limit - a. Share the
-- region proof, including the non-wrapping subtraction, but evaluate
-- each codec's subsequent arithmetic with the actual word semantics.
private inductive SumWord where
  | a | b | literal (n : Nat) | room | sum
  | blocks | aligned | span | framed
  | biased | advanced
  deriving DecidableEq

private def sumValue (limit a b : Nat) : SumWord → Nat
  | .a => a
  | .b => b
  | .literal n => n % 2^64
  | .room => limit - a
  | .sum => (a + b) % 2^64
  | .framed => ((a + b) % 2^64 + 2) % 2^64
  | .blocks => (a + b) % 2^64 / 8
  | .aligned => ((a + b) % 2^64 / 8 * 8) % 2^64
  | .span => (((a + b) % 2^64 / 8 * 8) % 2^64 + 8) % 2^64
  | .biased => ((a + b) % 2^64 + 1) % 2^64
  | .advanced => (((a + b) % 2^64 + 1) % 2^64 * 128) % 2^64

private theorem sumBound {limit a b : Nat} (hl : limit < 2^64) (ha : a < 2^64)
    (hb : b < 2^64) (w : SumWord) : sumValue limit a b w < 2^64 := by
  cases w <;> simp only [sumValue] <;> first
    | exact Nat.mod_lt _ (Nat.two_pow_pos 64)
    | omega

private def sumOp (limit : Nat) (first : Rank) : BinOp → SumWord → SumWord → Option SumWord
  | .sub, .literal n, .a | .subUnchecked, .literal n, .a =>
    if n = limit ∧ first ≠ .gt then some .room else none
  | .add, .a, .b => some .sum
  | .shr, .sum, .literal 3 => some .blocks
  | .mul, .blocks, .literal 8 => some .aligned
  | .add, .aligned, .literal 8 => some .span
  | .add, .sum, .literal 2 => some .framed
  | .add, .sum, .literal 1 => some .biased
  | .mul, .biased, .literal 128 => some .advanced
  | _, _, _ => none

private theorem sumOp_sound {cap limit a b : Nat} (hc : cap ≤ limit) (hl : limit < 2^64)
    (ha : a < 2^64) (hb : b < 2^64) {op : BinOp} {x y z : SumWord}
    (h : sumOp limit (relation a cap) op x y = some z) :
    valBinOp? op (Specs.word (sumValue limit a b x)) (Specs.word (sumValue limit a b y)) =
      some (Specs.word (sumValue limit a b z)) := by
  have bound := sumBound hl ha hb
  have fits (w : SumWord) : (BitVec.ofNat 128 (sumValue limit a b w)).toNat < intWidthModulus .i64 :=
    by rw [wordBits (bound w)]; exact bound w
  unfold sumOp at h
  split at h <;> try contradiction
  · split at h <;> try contradiction
    rename_i n ok
    have ⟨eq, le⟩ := ok
    subst n
    cases h
    have fit := Nat.le_trans (noWrap le) hc
    unfold valBinOp? Specs.word
    rw [evalBinOp_sub_unsigned_eq .i64 (fits _) (fits _), wordBits (bound _), wordBits (bound _)]
    simp only [sumValue, Nat.mod_eq_of_lt hl]
    have exactSub : Nat.mod (limit + (intWidthModulus .i64 - a)) (intWidthModulus .i64) =
        limit - a := by
      change (limit + (2^64 - a)) % 2^64 = limit - a
      omega
    rw [exactSub]
  · split at h <;> try contradiction
    rename_i n ok
    have ⟨eq, le⟩ := ok
    subst n
    cases h
    have fit := Nat.le_trans (noWrap le) hc
    unfold valBinOp? Specs.word
    rw [evalBinOp_subUnchecked_unsigned_of_le .i64 (fits _) (fits _) (by
          rw [wordBits (bound _), wordBits (bound _)]
          simpa only [sumValue, Nat.mod_eq_of_lt hl] using fit),
        wordBits (bound _), wordBits (bound _)]
    simp only [sumValue, Nat.mod_eq_of_lt hl]
  all_goals
    cases h
    unfold valBinOp? Specs.word
    first
    | rw [evalBinOp_add_unsigned_eq .i64 (fits _) (fits _)]
    | rw [evalBinOp_mul_unsigned_eq .i64 (fits _) (fits _)]
    | rw [evalBinOp_shr_unsigned_eq .i64 .i64 (fits _) (fits _),
          Nat.shiftRight_eq', Nat.shiftRight_eq_div_pow]
    rw [wordBits (bound _), wordBits (bound _)]
    rfl

private def sumOps (limit : Nat) (first : Rank) : Arithmetic SumWord :=
  ⟨(fun | 0 => some .a | 1 => some .b | _ => none), .literal, sumOp limit first⟩

private def sumOrder (cap : Nat) (first second : Rank) : SumWord → SumWord → Option Rank
  | .a, .literal n => if n = cap then some first else none
  | .literal n, .a => if n = cap then some first.swap else none
  | .b, .room => some second
  | .room, .b => some second.swap
  | _, _ => none

private def sumModel (cap limit : Nat) (result : SumWord) (first second : Rank) :
    WordModel SumWord :=
  ⟨readArithmetic (sumOps limit first), sumOrder cap first second,
    if first ≠ .gt ∧ second ≠ .gt then result else .literal 0⟩

private def checkSumTree (cap limit : Nat) (result : SumWord) (tree : SymTreeV2) : Bool :=
  everyRank fun first => everyRank fun second =>
    checkRegion (sumModel cap limit result first second) tree

private theorem checkSumTree_sound {cap limit : Nat} {result : SumWord} {tree : SymTreeV2}
    {expected : Val} (hc : cap ≤ limit) (hl : limit < 2^64)
    (cert : checkSumTree cap limit result tree = true)
    {a b : Nat} (ha : a < 2^64) (hb : b < 2^64)
    (spec : Specs.word (if a ≤ cap ∧ a + b ≤ limit then sumValue limit a b result else 0) =
      expected) : checkTree [Specs.word a, Specs.word b] expected tree = true := by
  let first := relation a cap
  let second := relation b (limit - a)
  apply checkRegion_sound (value := sumValue limit a b) _ tree
    (everyRank_sound (everyRank_sound cert first) second)
  refine ⟨sumBound hl ha hb, ?_, ?_, ?_⟩
  · intro v w h
    refine readArithmetic_sound (ops := sumOps limit first) ?_ ?_ ?_ v w h
    · intro i u hu
      match i with
      | 0 | 1 => cases hu; rfl
      | _ + 2 => cases hu
    · exact fun _ lt => Nat.mod_eq_of_lt lt
    · exact fun step => sumOp_sound hc hl ha hb step
  · intro x y o h
    change sumOrder cap first second x y = some o at h
    unfold sumOrder at h
    split at h <;> try contradiction
    all_goals try split at h <;> try contradiction
    all_goals
      try rename_i eq; subst eq
      rw [← Option.some.inj h]
      simp only [sumValue, Nat.mod_eq_of_lt (Nat.lt_of_le_of_lt hc hl)]
      first | rfl | exact relation_swap _ _
  · rw [← spec]
    simp only [sumModel, first, second, ne_eq, rankGt]
    split <;> split <;> first | rfl | exact False.elim (by
      simp only [Decidable.not_and_iff_or_not, Nat.not_lt] at *
      omega)

private abbrev checkTreeEntryTree := checkSumTree (2^64 - 3) (2^64 - 3) .framed

private theorem checkTreeEntryTree_sound {tree : SymTreeV2} (cert : checkTreeEntryTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.treeEntryLen a b) tree = true := by
  apply checkSumTree_sound (by decide) (by decide) cert ha hb
  simp only [Specs.treeEntryLen, sumValue]
  split <;> split <;> first
    | rfl
    | congr 1 <;> try simp only [Decidable.not_and_iff_or_not] at *
      all_goals omega

private abbrev checkEntryTree := checkSumTree (2^64 - 9) (2^64 - 9) .span
private abbrev checkContinuationTree := checkSumTree 127 (2^57 - 2) .advanced

private theorem checkEntryTree_sound {tree : SymTreeV2} (cert : checkEntryTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.entrySpan a b) tree = true := by
  apply checkSumTree_sound (by decide) (by decide) cert ha hb
  simp only [Specs.entrySpan, sumValue]
  split <;> split <;> first
    | rfl
    | congr 1 <;> try simp only [Decidable.not_and_iff_or_not] at *
      all_goals omega

private theorem checkContinuationTree_sound {tree : SymTreeV2}
    (cert : checkContinuationTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.continuationValue a b) tree = true := by
  apply checkSumTree_sound (by decide) (by decide) cert ha hb
  simp only [Specs.continuationValue, sumValue]
  split <;> split <;> first
    | rfl
    | congr 1 <;> try simp only [Decidable.not_and_iff_or_not] at *
      all_goals omega

-- The chunk cursor, first offset, following offset and body bound are
-- independent inputs. Only admit subtraction on nondecreasing offsets.
private inductive ChunkWord where
  | cursor | start | stop | limit | span | literal (n : Nat)
  deriving DecidableEq

private def chunkValue (a b c d : Nat) : ChunkWord → Nat
  | .cursor => a
  | .start => b
  | .stop => c
  | .limit => d
  | .span => c - b
  | .literal n => n % 2^64

private def chunkStep (direction : Rank) : BinOp → ChunkWord → ChunkWord → Option ChunkWord
  | .sub, .stop, .start | .subUnchecked, .stop, .start =>
    if direction = .gt then none else some .span
  | _, _, _ => none

private def chunkOps (direction : Rank) : Arithmetic ChunkWord :=
  ⟨(fun | 0 => some .cursor | 1 => some .start | 2 => some .stop | 3 => some .limit
        | _ => none), .literal, chunkStep direction⟩

private def chunkOrder (position direction bound : Rank) : ChunkWord → ChunkWord → Option Rank
  | .start, .cursor => some position
  | .cursor, .start => some position.swap
  | .start, .stop => some direction
  | .stop, .start => some direction.swap
  | .stop, .limit => some bound
  | .limit, .stop => some bound.swap
  | _, _ => none

private def chunkModel (p r s : Rank) : WordModel ChunkWord :=
  ⟨readArithmetic (chunkOps r), chunkOrder p r s,
    if p = .eq ∧ r ≠ .gt ∧ s ≠ .gt then .span else .literal (2^64 - 1)⟩

private def checkChunkTree (tree : SymTreeV2) : Bool :=
  everyRank fun p => everyRank fun r => everyRank fun s =>
    checkRegion (chunkModel p r s) tree

private theorem checkChunkTree_sound {tree : SymTreeV2} (cert : checkChunkTree tree = true)
    (a b c d : Nat) (ha : a < 2^64) (hb : b < 2^64) (hc : c < 2^64) (hd : d < 2^64) :
    checkTree [Specs.word a, Specs.word b, Specs.word c, Specs.word d]
      (Specs.chunkSpan a b c d) tree = true := by
  let p := relation b a
  let r := relation b c
  let s := relation c d
  apply checkRegion_sound (value := chunkValue a b c d) _ tree
    (everyRank_sound (everyRank_sound (everyRank_sound cert p) r) s)
  constructor
  · intro w
    cases w <;> simp only [chunkValue] <;> omega
  · intro v w h
    refine readArithmetic_sound (ops := chunkOps r) ?_ ?_ ?_ v w h
    · intro i u hu
      match i with
      | 0 | 1 | 2 | 3 => cases hu; rfl
      | _ + 4 => cases hu
    · exact fun _ lt => Nat.mod_eq_of_lt lt
    · intro op x y z step
      change chunkStep r op x y = some z at step
      unfold chunkStep at step
      split at step <;> try contradiction
      all_goals
        split at step <;> try contradiction
        rename_i fit
        cases step
        have le : b ≤ c := noWrap fit
        simp only [chunkValue]
        unfold valBinOp? Specs.word
      · rw [evalBinOp_sub_unsigned_eq .i64 (by rw [wordBits hc]; exact hc)
            (by rw [wordBits hb]; exact hb), wordBits hc, wordBits hb]
        have eq : Nat.mod (c + (intWidthModulus .i64 - b)) (intWidthModulus .i64) = c - b := by
          change (c + (2^64 - b)) % 2^64 = c - b
          omega
        rw [eq]
      · rw [evalBinOp_subUnchecked_unsigned_of_le .i64 (by rw [wordBits hc]; exact hc)
            (by rw [wordBits hb]; exact hb) (by rw [wordBits hb, wordBits hc]; exact le),
            wordBits hc, wordBits hb]
  · intro x y o h
    change chunkOrder p r s x y = some o at h
    unfold chunkOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · simp only [chunkModel, p, r, s, ne_eq, rankEq, rankGt, Nat.not_lt, Specs.chunkSpan]
    split <;> split <;> simp only [chunkValue, Decidable.not_and_iff_or_not] at * <;>
      first | rfl | congr 1 <;> omega

-- Reuse the digit reader's exact modular successor. The first comparison
-- proves the successor fits before it can supply a corrected commit date.
private def dateOrder (room later : Rank) : DigitWord → DigitWord → Option Rank
  | .input, .literal n => if n = 2^64 - 1 then some room else none
  | .literal n, .input => if n = 2^64 - 1 then some room.swap else none
  | .raw, .biased => some later
  | .biased, .raw => some later.swap
  | _, _ => none

private def dateModel (room later : Rank) : WordModel DigitWord :=
  ⟨readDigit, dateOrder room later,
    if room = .lt then (if later = .gt then .raw else .biased) else .literal 0⟩

private def checkDateTree (tree : SymTreeV2) : Bool :=
  everyRank fun room => everyRank fun later => checkRegion (dateModel room later) tree

private theorem checkDateTree_sound {tree : SymTreeV2} (cert : checkDateTree tree = true)
    (parent time : Nat) (hp : parent < 2^64) (ht : time < 2^64) :
    checkTree [Specs.word parent, Specs.word time] (Specs.correctedDate parent time) tree = true := by
  let room := relation parent (2^64 - 1)
  let later := relation time ((parent + 1) % 2^64)
  apply checkRegion_sound (value := digitValue parent time) _ tree
    (everyRank_sound (everyRank_sound cert room) later)
  refine ⟨digitBound hp ht, fun h => readDigit_sound hp ht _ _ h, ?_, ?_⟩
  · intro x y o h
    change dateOrder room later x y = some o at h
    unfold dateOrder at h
    split at h <;> try contradiction
    all_goals try split at h <;> try contradiction
    all_goals
      try rename_i eq; subst eq
      cases h
      first | rfl | exact relation_swap _ _
  · simp only [dateModel, room, later, rankLt, rankGt, Specs.correctedDate]
    split
    · split <;> split <;> simp only [digitValue] <;> congr 1 <;> omega
    · split <;> first | rfl | exact False.elim (by omega)

private abbrev checkLayerEndTree := checkSumTree 1879048191 1879048191 .sum

private theorem checkLayerEndTree_sound {tree : SymTreeV2} (cert : checkLayerEndTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.layerEnd a b) tree = true := by
  apply checkSumTree_sound (by decide) (by decide) cert ha hb
  simp only [Specs.layerEnd, sumValue]
  split <;> split <;> first
    | rfl
    | congr 1 <;> try simp only [Decidable.not_and_iff_or_not] at *
      all_goals omega

private def selectOffsetOrder (rank : Rank) : DigitWord → DigitWord → Option Rank
  | .input, .literal n => if n = 2147483648 then some rank else none
  | .literal n, .input => if n = 2147483648 then some rank.swap else none
  | _, _ => none

private def selectOffsetModel (rank : Rank) : WordModel DigitWord :=
  ⟨readDigit, selectOffsetOrder rank, if rank = .lt then .input else .raw⟩

private def checkSelectOffsetTree (tree : SymTreeV2) : Bool :=
  everyRank fun r => checkRegion (selectOffsetModel r) tree

private theorem checkSelectOffsetTree_sound {tree : SymTreeV2} (cert : checkSelectOffsetTree tree = true)
    (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.selectOffset a b) tree = true := by
  let r := relation a (2147483648)
  apply checkRegion_sound (value := digitValue a b) _ tree (everyRank_sound cert r)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change selectOffsetOrder r x y = some o at h
    unfold selectOffsetOrder at h
    split at h <;> try contradiction
    all_goals
      split at h <;> try contradiction
      rename_i eq
      subst eq
      cases h
      first | rfl | exact relation_swap _ _
  · simp only [selectOffsetModel, r, rankLt, Specs.selectOffset]
    split <;> rfl

private def clampOrder (rank : Rank) : DigitWord → DigitWord → Option Rank
  | .input, .raw => some rank
  | .raw, .input => some rank.swap
  | _, _ => none

private def clampModel (rank : Rank) : WordModel DigitWord :=
  ⟨readDigit, clampOrder rank, if rank = .lt then .input else .raw⟩

private def checkClampLevelTree (tree : SymTreeV2) : Bool :=
  everyRank fun r => checkRegion (clampModel r) tree

private theorem checkClampLevelTree_sound {tree : SymTreeV2}
    (cert : checkClampLevelTree tree = true) (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.clampLevel a b) tree = true := by
  let r := relation a b
  apply checkRegion_sound (value := digitValue a b) _ tree (everyRank_sound cert r)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change clampOrder r x y = some o at h
    unfold clampOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · simp only [clampModel, r, rankLt, Specs.clampLevel]
    split <;> rfl

private theorem matchCons {args : List Val} {tys : List MirTy}
    (h : checkArgsMatchV2 args (u64Ty :: tys) = true) :
    ∃ a rest, a < 2^64 ∧ args = Specs.word a :: rest ∧ checkArgsMatchV2 rest tys = true := by
  cases args with
  | nil => cases h
  | cons v rest =>
    have ⟨hv, hr⟩ := (Bool.and_eq_true _ _).mp h
    have ⟨a, ha, eq⟩ := wordArgument hv
    exact ⟨a, rest, ha, by rw [eq], hr⟩

private theorem fourWordFunction {result : Nat → Nat → Nat → Nat → Val}
    {p : Program} {id : Nat} {body : Body} {tree : SymTreeV2}
    (hBody : Trusted.MirSemantics.getElem? p.bodies id = some body)
    (hAdm : BodyStaticAdmittedV2 p body = true)
    (hParams : (body.locals.drop 1).take body.argumentCount = [u64Ty, u64Ty, u64Ty, u64Ty])
    (hCount : body.argumentCount = 4)
    (hExec : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 id body) [] = .ok tree)
    (cert : ∀ a b c d, a < 2^64 → b < 2^64 → c < 2^64 → d < 2^64 →
      checkTree [Specs.word a, Specs.word b, Specs.word c, Specs.word d] (result a b c d) tree = true)
    (q : Query) (hValid : ValidEntryArgsV2 body q) :
    WellFormedV2 (entryProgForBody p id) q ∧
      ∃ a b c d : Nat, a < 2^64 ∧ b < 2^64 ∧ c < 2^64 ∧ d < 2^64 ∧
        q.args = [Specs.word a, Specs.word b, Specs.word c, Specs.word d] ∧
        Specs.returns (entryProgForBody p id) q (result a b c d) := by
  have hCheck := hValid.2.1
  rw [hParams] at hCheck
  have ⟨a, rest, ha, hArgs, hr⟩ := matchCons hCheck
  have ⟨b, tail, hb, e, ht⟩ := matchCons hr
  have ⟨x, y, hTail, hx, hy⟩ := checkArgsMatchV2_pair_inv ht
  have ⟨c, hc, ex⟩ := wordArgument hx
  have ⟨d, hd, ey⟩ := wordArgument hy
  rw [e, hTail, ex, ey] at hArgs
  have hLen : ∀ k, k < body.argumentCount →
      ∃ v, Trusted.MirSemantics.getElem? q.args k = some v := by
    rw [hArgs, hCount]
    intro k hk
    match k with
    | 0 | 1 | 2 | 3 => exact ⟨_, rfl⟩
    | _ + 4 => exact False.elim (by omega)
  have check : checkTree q.args (result a b c d) tree = true := by
    rw [hArgs]; exact cert a b c d ha hb hc hd
  have h := symExecV2_exact_of_tree hBody hAdm hValid (by rw [hParams]; rfl) hLen hExec
      (fun _ _ hf => False.elim hf) (fun _ _ _ _ _ hf => False.elim hf)
      (checkTreeSound tree check)
  exact ⟨h.1, a, b, c, d, ha, hb, hc, hd, hArgs, h.2⟩

private theorem wordFunction {result : Nat → Nat → Val} {p : Program} {id : Nat}
    {body : Body} {tree : SymTreeV2}
    (hBody : Trusted.MirSemantics.getElem? p.bodies id = some body)
    (hAdm : BodyStaticAdmittedV2 p body = true)
    (hParams : (body.locals.drop 1).take body.argumentCount = [u64Ty, u64Ty])
    (hCount : body.argumentCount = 2)
    (hExec : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 id body) [] = .ok tree)
    (cert : ∀ a d, a < 2^64 → d < 2^64 →
      checkTree [Specs.word a, Specs.word d] (result a d) tree = true)
    (q : Query) (hValid : ValidEntryArgsV2 body q) :
    WellFormedV2 (entryProgForBody p id) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody p id) q (result a d) := by
  have hCheck := hValid.2.1
  rw [hParams] at hCheck
  have ⟨x, y, hArgs, hx, hy⟩ := checkArgsMatchV2_pair_inv hCheck
  have ⟨a, ha, ex⟩ := wordArgument hx
  have ⟨d, hd, ey⟩ := wordArgument hy
  rw [ex, ey] at hArgs
  have hLen : ∀ k, k < body.argumentCount →
      ∃ v, Trusted.MirSemantics.getElem? q.args k = some v := by
    rw [hArgs, hCount]
    intro k hk
    match k with
    | 0 => exact ⟨_, rfl⟩
    | 1 => exact ⟨_, rfl⟩
    | _ + 2 => exact False.elim (by omega)
  have hc : checkTree q.args (result a d) tree = true := by
    rw [hArgs]; exact cert a d ha hd
  have h := symExecV2_exact_of_tree hBody hAdm hValid (by rw [hParams]; rfl) hLen hExec
      (fun _ _ hf => False.elim hf) (fun _ _ _ _ _ hf => False.elim hf)
      (checkTreeSound tree hc)
  exact ⟨h.1, a, d, ha, hd, hArgs, h.2⟩

private theorem bundleDelimiterCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_0 q) :
    WellFormedV2 (entryProgForBody Captured.program 0) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 0) q (Specs.bundleDelimiter n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem bundleKeyByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_1 q) :
    WellFormedV2 (entryProgForBody Captured.program 1) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 1) q (Specs.bundleKeyByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem bundleValueByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_2 q) :
    WellFormedV2 (entryProgForBody Captured.program 2) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 2) q (Specs.bundleValueByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkChunkBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 3 body) [] = .ok tree) :
    Bool :=
  [(44, 45, 47, 48), (44, 44, 44, 48), (44, 44, 42, 48),
   (44, 44, 49, 48), (44, 44, 48, 48), (1, 1, 2^64 - 1, 2^64 - 1)].all
    fun (a, b, c, d) => checkTree [Specs.word a, Specs.word b, Specs.word c, Specs.word d]
      (Specs.chunkSpan a b c d) tree

private theorem chunkBoundary : checkChunkBoundary Captured.body_3 rfl = true := by rfl

private theorem chunkCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_3 q) :
    WellFormedV2 (entryProgForBody Captured.program 3) q ∧
      ∃ a b c d : Nat, a < 2^64 ∧ b < 2^64 ∧ c < 2^64 ∧ d < 2^64 ∧
        q.args = [Specs.word a, Specs.word b, Specs.word c, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 3) q (Specs.chunkSpan a b c d) :=
  fourWordFunction (result := Specs.chunkSpan) (p := Captured.program) (id := 3)
    (body := Captured.body_3) rfl rfl rfl rfl rfl (checkChunkTree_sound (by rfl)) q hValid

private noncomputable def checkDateBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 4 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (8, 7), (8, 9), (8, 10), (2^64 - 2, 0), (2^64 - 1, 7)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.correctedDate a b) tree

private theorem dateBoundary : checkDateBoundary Captured.body_4 rfl = true := by rfl

private theorem dateCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_4 q) :
    WellFormedV2 (entryProgForBody Captured.program 4) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 4) q (Specs.correctedDate a b) :=
  wordFunction (result := Specs.correctedDate) (p := Captured.program) (id := 4)
    (body := Captured.body_4) rfl rfl rfl rfl rfl (checkDateTree_sound (by rfl)) q hValid

private noncomputable def checkLayerEndBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 5 body) [] = .ok tree) :
    Bool :=
  [(0, 1), (1, 1), (1879048191, 0), (1879048190, 1), (1879048191, 1), (2^64 - 1, 1)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.layerEnd a b) tree

private theorem layerEndBoundary : checkLayerEndBoundary Captured.body_5 rfl = true := by rfl

private theorem layerEndCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_5 q) :
    WellFormedV2 (entryProgForBody Captured.program 5) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 5) q (Specs.layerEnd a b) :=
  wordFunction (result := Specs.layerEnd) (p := Captured.program) (id := 5)
    (body := Captured.body_5) rfl rfl rfl rfl rfl (checkLayerEndTree_sound (by rfl)) q hValid

private noncomputable def checkClampLevelBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 6 body) [] = .ok tree) :
    Bool :=
  [(0, 1), (1, 2), (1073741824, 1073741823), (2^64 - 1, 0), (2, 2)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.clampLevel a b) tree

private theorem clampLevelBoundary : checkClampLevelBoundary Captured.body_6 rfl = true := by rfl

private theorem clampLevelCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_6 q) :
    WellFormedV2 (entryProgForBody Captured.program 6) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 6) q (Specs.clampLevel a b) :=
  wordFunction (result := Specs.clampLevel) (p := Captured.program) (id := 6)
    (body := Captured.body_6) rfl rfl rfl rfl rfl (checkClampLevelTree_sound (by rfl)) q hValid

private theorem directParentCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_7 q) :
    WellFormedV2 (entryProgForBody Captured.program 7) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 7) q (Specs.directParent n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexHighCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_8 q) :
    WellFormedV2 (entryProgForBody Captured.program 8) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 8) q (Specs.indexHigh n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem edgeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_9 q) :
    WellFormedV2 (entryProgForBody Captured.program 9) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 9) q (Specs.terminalEdge n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkSelectOffsetBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 10 body) [] = .ok tree) :
    Bool :=
  [(0, 7), (2147483647, 1), (2147483648, 2^64 - 1), (2^32 - 1, 7)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.selectOffset a b) tree

private theorem selectOffsetBoundary : checkSelectOffsetBoundary Captured.body_10 rfl = true := by rfl

private theorem selectOffsetCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_10 q) :
    WellFormedV2 (entryProgForBody Captured.program 10) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 10) q (Specs.selectOffset a b) :=
  wordFunction (result := Specs.selectOffset) (p := Captured.program) (id := 10)
    (body := Captured.body_10) rfl rfl rfl rfl rfl (checkSelectOffsetTree_sound (by rfl)) q hValid

private theorem timeHighCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_11 q) :
    WellFormedV2 (entryProgForBody Captured.program 11) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 11) q (Specs.timeHigh n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configKeyFirstCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_12 q) :
    WellFormedV2 (entryProgForBody Captured.program 12) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 12) q (Specs.configKeyFirstByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configKeyNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_13 q) :
    WellFormedV2 (entryProgForBody Captured.program 13) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 13) q (Specs.configKeyNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configSectionNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_14 q) :
    WellFormedV2 (entryProgForBody Captured.program 14) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 14) q (Specs.configSectionNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem dagCoveredCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_15 q) :
    WellFormedV2 (entryProgForBody Captured.program 15) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 15) q (Specs.dagCovered n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem dagCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_16 q) :
    WellFormedV2 (entryProgForBody Captured.program 16) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 16) q (Specs.bothTips n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexAssumeValidCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_17 q) :
    WellFormedV2 (entryProgForBody Captured.program 17) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 17) q (Specs.indexAssumeValid n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkEntryBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 18 body) [] = .ok tree) :
    Bool :=
  [(62, 1), (62, 2), (62, 3), (62, 2^64 - 71), (2^64 - 1, 1)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.entrySpan a b) tree

private theorem entryBoundary : checkEntryBoundary Captured.body_18 rfl = true := by rfl

private theorem entryCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_18 q) :
    WellFormedV2 (entryProgForBody Captured.program 18) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 18) q (Specs.entrySpan a b) :=
  wordFunction (result := Specs.entrySpan) (p := Captured.program) (id := 18)
    (body := Captured.body_18) rfl rfl rfl rfl rfl (checkEntryTree_sound (by rfl)) q hValid

private theorem indexExtendedCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_19 q) :
    WellFormedV2 (entryProgForBody Captured.program 19) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 19) q (Specs.indexExtended n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem optionalExtensionCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_20 q) :
    WellFormedV2 (entryProgForBody Captured.program 20) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 20) q (Specs.optionalExtension n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexStageCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_21 q) :
    WellFormedV2 (entryProgForBody Captured.program 21) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 21) q (Specs.indexStage n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeBinaryCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_22 q) :
    WellFormedV2 (entryProgForBody Captured.program 22) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 22) q (Specs.mergeBinary n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeChoiceCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_23 q) :
    WellFormedV2 (entryProgForBody Captured.program 23) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 23) q (Specs.mergeChoice n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeSpaceCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_24 q) :
    WellFormedV2 (entryProgForBody Captured.program 24) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 24) q (Specs.mergeSpace n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem objectSizeDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_25 q) :
    WellFormedV2 (entryProgForBody Captured.program 25) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 25) q (Specs.objectSizeDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem identityForbiddenCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_26 q) :
    WellFormedV2 (entryProgForBody Captured.program 26) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 26) q (Specs.identityForbidden n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem reflogMessageCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_27 q) :
    WellFormedV2 (entryProgForBody Captured.program 27) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 27) q (Specs.reflogMessageByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkDecimalBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 28 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (12, 9), (1, 10), (2^64 / 10, 5), (2^64 / 10, 6), (2^64 / 10, 7),
   (2^64 / 10 + 1, 0)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.decimalStep a b) tree

private theorem decimalBoundary : checkDecimalBoundary Captured.body_28 rfl = true := by rfl

private theorem decimalCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_28 q) :
    WellFormedV2 (entryProgForBody Captured.program 28) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 28) q (Specs.decimalStep a b) :=
  wordFunction (result := Specs.decimalStep) (p := Captured.program) (id := 28)
    (body := Captured.body_28) rfl rfl rfl rfl rfl (checkDecimalTree_sound (by rfl)) q hValid

private theorem oidCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_29 q) :
    WellFormedV2 (entryProgForBody Captured.program 29) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 29) q (Specs.hex n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem oidDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_30 q) :
    WellFormedV2 (entryProgForBody Captured.program 30) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 30) q (Specs.oidDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

-- Require successful execution even for the negative control. Only a
-- wrong result at the header, zero distance or underflow counts as a hit.
private noncomputable def checkDeltaBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 31 body) [] = .ok tree) :
    Bool :=
  [1, 0, 14].all fun d => checkTree [Specs.word 13, Specs.word d] (Specs.deltaBase 13 d) tree

private theorem deltaBoundary : checkDeltaBoundary Captured.body_31 rfl = true := by rfl

private theorem deltaCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_31 q) :
    WellFormedV2 (entryProgForBody Captured.program 31) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 31) q (Specs.deltaBase a d) :=
  wordFunction (result := Specs.deltaBase) (p := Captured.program) (id := 31) (body := Captured.body_31)
    rfl rfl rfl rfl rfl (checkDeltaTree_sound (by rfl)) q hValid

private noncomputable def checkOffsetBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 32 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (2^57 - 2, 255), (2^57 - 1, 127)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.offsetDigit a b) tree

private theorem offsetBoundary : checkOffsetBoundary Captured.body_32 rfl = true := by rfl

private theorem offsetCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_32 q) :
    WellFormedV2 (entryProgForBody Captured.program 32) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 32) q (Specs.offsetDigit a d) :=
  wordFunction (result := Specs.offsetDigit) (p := Captured.program) (id := 32) (body := Captured.body_32)
    rfl rfl rfl rfl rfl (checkOffsetTree_sound (by rfl)) q hValid

private noncomputable def checkSizeBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 33 body) [] = .ok tree) :
    Bool :=
  [(4, 255), (63, 1), (63, 2), (64, 0)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.sizeDigit a b) tree

private theorem sizeBoundary : checkSizeBoundary Captured.body_33 rfl = true := by rfl

private theorem sizeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_33 q) :
    WellFormedV2 (entryProgForBody Captured.program 33) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 33) q (Specs.sizeDigit a d) :=
  wordFunction (result := Specs.sizeDigit) (p := Captured.program) (id := 33) (body := Captured.body_33)
    rfl rfl rfl rfl rfl (checkSizeTree_sound (by rfl)) q hValid

private theorem packTypeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_36 q) :
    WellFormedV2 (entryProgForBody Captured.program 36) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 36) q (Specs.packType n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packSizeNibbleCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_42 q) :
    WellFormedV2 (entryProgForBody Captured.program 42) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 42) q (Specs.packSizeNibble n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem validSizeShiftCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_43 q) :
    WellFormedV2 (entryProgForBody Captured.program 43) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 43) q (Specs.validSizeShift n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packContinuesCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_44 q) :
    WellFormedV2 (entryProgForBody Captured.program 44) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 44) q (Specs.packContinues n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_45 q) :
    WellFormedV2 (entryProgForBody Captured.program 45) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 45) q (Specs.packDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem pathCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_46 q) :
    WellFormedV2 (entryProgForBody Captured.program 46) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 46) q (Specs.lower n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem forbiddenComponentCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_47 q) :
    WellFormedV2 (entryProgForBody Captured.program 47) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 47) q (Specs.forbiddenComponent n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkPacketBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 41 body) [] = .ok tree) :
    Bool :=
  [(0, 0, 0, 3), (1, 2, 3, 4), (15, 15, 15, 0), (15, 15, 15, 1), (0, 0, 0, 255)].all
    fun (a, b, c, d) => checkTree [Specs.word a, Specs.word b, Specs.word c, Specs.word d]
      (Specs.packetLength a b c d) tree

private theorem packetBoundary : checkPacketBoundary Captured.body_48 rfl = true := by rfl

private theorem packetLengthCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_48 q) :
    WellFormedV2 (entryProgForBody Captured.program 48) q ∧
      ∃ a b c d : Nat, a < 2^64 ∧ b < 2^64 ∧ c < 2^64 ∧ d < 2^64 ∧
        q.args = [Specs.word a, Specs.word b, Specs.word c, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 48) q (Specs.packetLength a b c d) :=
  fourWordFunction (result := Specs.packetLength) (p := Captured.program) (id := 48)
    (body := Captured.body_48) rfl rfl rfl rfl rfl (checkPacketTree_sound (by rfl)) q hValid

private theorem packetCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_49 q) :
    WellFormedV2 (entryProgForBody Captured.program 49) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 49) q (Specs.packetDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem refnameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_50 q) :
    WellFormedV2 (entryProgForBody Captured.program 50) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 50) q (Specs.forbidden n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem leadingDotCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_51 q) :
    WellFormedV2 (entryProgForBody Captured.program 51) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 51) q (Specs.leadingDot n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkContinuationBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 45 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (127, 128), (128, 0), (126, 2^57 - 128), (127, 2^57 - 128)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.continuationValue a b) tree

private theorem continuationBoundary : checkContinuationBoundary Captured.body_52 rfl = true := by rfl

private theorem continuationValueCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_52 q) :
    WellFormedV2 (entryProgForBody Captured.program 52) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 52) q (Specs.continuationValue a b) :=
  wordFunction (result := Specs.continuationValue) (p := Captured.program) (id := 52)
    (body := Captured.body_52) rfl rfl rfl rfl rfl (checkContinuationTree_sound (by rfl)) q hValid

private noncomputable def checkRestartBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 46 body) [] = .ok tree) :
    Bool :=
  [(6, 0), (5, 1), (6, 1), (9, 2), (196608, 65535), (196612, 65536)].all fun (a, b) =>
    checkTree [Specs.word a, Specs.word b] (Specs.restartBytes a b) tree

private theorem restartBoundary : checkRestartBoundary Captured.body_53 rfl = true := by rfl

private theorem restartCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_53 q) :
    WellFormedV2 (entryProgForBody Captured.program 53) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 53) q (Specs.restartBytes a b) :=
  wordFunction (result := Specs.restartBytes) (p := Captured.program) (id := 53)
    (body := Captured.body_53) rfl rfl rfl rfl rfl (checkRestartTree_sound (by rfl)) q hValid

private theorem valueTagCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_54 q) :
    WellFormedV2 (entryProgForBody Captured.program 54) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 54) q (Specs.valueTag n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem continuationCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_55 q) :
    WellFormedV2 (entryProgForBody Captured.program 55) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 55) q (Specs.continuation n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem digitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_56 q) :
    WellFormedV2 (entryProgForBody Captured.program 56) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 56) q (Specs.base128Digit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem resolveUndoTerminatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_57 q) :
    WellFormedV2 (entryProgForBody Captured.program 57) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 57) q (Specs.resolveUndoTerminator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem resolveUndoModeDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_58 q) :
    WellFormedV2 (entryProgForBody Captured.program 58) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 58) q (Specs.resolveUndoModeDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshFirstCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_59 q) :
    WellFormedV2 (entryProgForBody Captured.program 59) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 59) q (Specs.sshFirstByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_60 q) :
    WellFormedV2 (entryProgForBody Captured.program 60) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 60) q (Specs.sshNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshPathCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_61 q) :
    WellFormedV2 (entryProgForBody Captured.program 61) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 61) q (Specs.sshPathByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshQuoteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_62 q) :
    WellFormedV2 (entryProgForBody Captured.program 62) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 62) q (Specs.sshQuoteByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem doublePaddingCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_63 q) :
    WellFormedV2 (entryProgForBody Captured.program 63) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 63) q (Specs.doublePadding n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshsigPaddingCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_64 q) :
    WellFormedV2 (entryProgForBody Captured.program 64) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 64) q (Specs.sshsigPadding n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshsigVersionCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_65 q) :
    WellFormedV2 (entryProgForBody Captured.program 65) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 65) q (Specs.sshsigVersion n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem capabilityKeyByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_66 q) :
    WellFormedV2 (entryProgForBody Captured.program 66) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 66) q (Specs.capabilityKeyByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem pushSchemeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_67 q) :
    WellFormedV2 (entryProgForBody Captured.program 67) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 67) q (Specs.pushScheme n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem serverOptionByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_68 q) :
    WellFormedV2 (entryProgForBody Captured.program 68) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 68) q (Specs.serverOptionByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem shallowRevisionByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_69 q) :
    WellFormedV2 (entryProgForBody Captured.program 69) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 69) q (Specs.shallowRevisionByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem urlByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_70 q) :
    WellFormedV2 (entryProgForBody Captured.program 70) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 70) q (Specs.urlByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkTreeEntryBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 64 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (26, 1), (26, 2^64 - 29), (26, 2^64 - 28), (26, 2^64 - 27), (2^64 - 1, 1)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.treeEntryLen a b) tree

private theorem treeEntryBoundary : checkTreeEntryBoundary Captured.body_71 rfl = true := by rfl

private theorem treeEntryCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_71 q) :
    WellFormedV2 (entryProgForBody Captured.program 71) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 71) q (Specs.treeEntryLen a b) :=
  wordFunction (result := Specs.treeEntryLen) (p := Captured.program) (id := 71)
    (body := Captured.body_71) rfl rfl rfl rfl rfl (checkTreeEntryTree_sound (by rfl)) q hValid

private theorem treeModeSeparatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_72 q) :
    WellFormedV2 (entryProgForBody Captured.program 72) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 72) q (Specs.treeModeSeparator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem treeNameTerminatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_73 q) :
    WellFormedV2 (entryProgForBody Captured.program 73) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 73) q (Specs.treeNameTerminator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sortSuffixCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_74 q) :
    WellFormedV2 (entryProgForBody Captured.program 74) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 74) q (Specs.sortSuffix n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem userExecutableCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_75 q) :
    WellFormedV2 (entryProgForBody Captured.program 75) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 75) q (Specs.userExecutable n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem writeNeedsHeadLockCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_76 q) :
    WellFormedV2 (entryProgForBody Captured.program 76) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 76) q (Specs.writeNeedsHeadLock n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem requiresHeadMatchCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_77 q) :
    WellFormedV2 (entryProgForBody Captured.program 77) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 77) q (Specs.requiresHeadMatch n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid


private def copySpanModel (rank : Rank) : WordModel DigitWord :=
  ⟨readDigit, clampOrder rank, if rank = .lt then .literal 0 else .raw⟩

private def checkCopySpanTree (tree : SymTreeV2) : Bool :=
  everyRank fun r => checkRegion (copySpanModel r) tree

private theorem checkCopySpanTree_sound {tree : SymTreeV2}
    (cert : checkCopySpanTree tree = true) (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.copySpan a b) tree = true := by
  let r := relation a b
  apply checkRegion_sound (value := digitValue a b) _ tree (everyRank_sound cert r)
  refine ⟨digitBound ha hb, fun h => readDigit_sound ha hb _ _ h, ?_, ?_⟩
  · intro x y o h
    change clampOrder r x y = some o at h
    unfold clampOrder at h
    split at h <;> try contradiction
    all_goals cases h; first | rfl | exact relation_swap _ _
  · simp only [copySpanModel, r, rankLt, Specs.copySpan]
    split <;> split <;> first | rfl | exact False.elim (by omega)

private abbrev checkCrossPathSlackTree := checkSumTree 254 254 .biased

private theorem checkCrossPathSlackTree_sound {tree : SymTreeV2}
    (cert : checkCrossPathSlackTree tree = true) (a b : Nat) (ha : a < 2^64) (hb : b < 2^64) :
    checkTree [Specs.word a, Specs.word b] (Specs.crossPathSlack a b) tree = true := by
  apply checkSumTree_sound (by decide) (by decide) cert ha hb
  simp only [Specs.crossPathSlack, sumValue]
  split <;> split <;> first
    | rfl
    | congr 1 <;> try simp only [Decidable.not_and_iff_or_not] at *
      all_goals omega

private noncomputable def checkCopySpanBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 64 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (0, 1), (1, 1), (2, 1), (2^64 - 1, 2^64 - 1)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.copySpan a b) tree

private theorem copySpanBoundary : checkCopySpanBoundary Captured.body_34 rfl = true := by rfl

private theorem copySpanCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_34 q) :
    WellFormedV2 (entryProgForBody Captured.program 34) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 34) q (Specs.copySpan a b) :=
  wordFunction (result := Specs.copySpan) (p := Captured.program) (id := 34)
    (body := Captured.body_34) rfl rfl rfl rfl rfl (checkCopySpanTree_sound (by rfl)) q hValid

private theorem insertOpcodeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_35 q) :
    WellFormedV2 (entryProgForBody Captured.program 35) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 35) q (Specs.insertOpcode n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkCrossPathSlackBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 64 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (254, 0), (255, 0), (0, 254), (0, 255), (1, 253), (1, 254), (2^64 - 1, 1)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.crossPathSlack a b) tree

private theorem crossPathSlackBoundary : checkCrossPathSlackBoundary Captured.body_38 rfl = true := by rfl

private theorem crossPathSlackCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_38 q) :
    WellFormedV2 (entryProgForBody Captured.program 38) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 38) q (Specs.crossPathSlack a b) :=
  wordFunction (result := Specs.crossPathSlack) (p := Captured.program) (id := 38)
    (body := Captured.body_38) rfl rfl rfl rfl rfl (checkCrossPathSlackTree_sound (by rfl)) q hValid

private theorem versionCharCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_41 q) :
    WellFormedV2 (entryProgForBody Captured.program 41) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 41) q (Specs.versionChar n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid


private def savingsModel (r : Region) : WordModel Word :=
  ⟨readWord r, relative r, if r.distanceOffset = .lt then .base else .zero⟩

private def checkCommitSavingsTree (tree : SymTreeV2) : Bool :=
  everyRank fun order => everyRank fun gap =>
    checkRegion (savingsModel ⟨false, order, gap⟩) tree &&
    checkRegion (savingsModel ⟨true, order, gap⟩) tree

private theorem checkCommitSavingsTree_sound {tree : SymTreeV2}
    (cert : checkCommitSavingsTree tree = true) (a d : Nat) (ha : a < 2^64) (hd : d < 2^64) :
    checkTree [Specs.word a, Specs.word d] (Specs.commitSavings a d) tree = true := by
  have sound : Models (savingsModel (region a d)) [Specs.word a, Specs.word d]
      (number a d) (Specs.commitSavings a d) := by
    refine ⟨bounded ha hd, fun h => readWord_sound ha hd h, fun h => relative_sound h, ?_⟩
    simp only [savingsModel, region, rankLt, Specs.commitSavings]
    split <;> rfl
  apply checkRegion_sound sound
  have all (r : Region) : checkRegion (savingsModel r) tree = true := by
    cases r with
    | mk positive order gap =>
      unfold checkCommitSavingsTree at cert
      have h := everyRank_sound (everyRank_sound cert order) gap
      cases positive
      · exact ((Bool.and_eq_true _ _).mp h).1
      · exact ((Bool.and_eq_true _ _).mp h).2
  exact all _

private noncomputable def checkCommitSavingsBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 64 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (1, 0), (1, 1), (1, 2), (1000, 700), (2^64 - 1, 0), (0, 2^64 - 1)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.commitSavings a b) tree

private theorem commitSavingsBoundary : checkCommitSavingsBoundary Captured.body_37 rfl = true := by rfl

private theorem commitSavingsCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_37 q) :
    WellFormedV2 (entryProgForBody Captured.program 37) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 37) q (Specs.commitSavings a b) :=
  wordFunction (result := Specs.commitSavings) (p := Captured.program) (id := 37)
    (body := Captured.body_37) rfl rfl rfl rfl rfl (checkCommitSavingsTree_sound (by rfl)) q hValid

private theorem emitKindSlotCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_40 q) :
    WellFormedV2 (entryProgForBody Captured.program 40) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 40) q (Specs.emitKindSlot n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private noncomputable def checkWindowBoundBoundary (body : Body) {tree : SymTreeV2}
    (_ : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 64 body) [] = .ok tree) :
    Bool :=
  [(0, 0), (0, 1), (1, 0), (1, 1), (2^64 - 1, 2), (2, 2^64 - 1)].all
    fun (a, b) => checkTree [Specs.word a, Specs.word b] (Specs.clampLevel a b) tree

private theorem windowBoundBoundary : checkWindowBoundBoundary Captured.body_39 rfl = true := by rfl

private theorem windowBoundCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_39 q) :
    WellFormedV2 (entryProgForBody Captured.program 39) q ∧
      ∃ a b : Nat, a < 2^64 ∧ b < 2^64 ∧ q.args = [Specs.word a, Specs.word b] ∧
        Specs.returns (entryProgForBody Captured.program 39) q (Specs.clampLevel a b) :=
  wordFunction (result := Specs.clampLevel) (p := Captured.program) (id := 39)
    (body := Captured.body_39) rfl rfl rfl rfl rfl (checkClampLevelTree_sound (by rfl)) q hValid

public theorem verify : Expected.claim := by
  refine ⟨rfl, rfl, rfl, rfl, rfl, rfl, ?_, ?_⟩
  · intro id body hFound
    match id, hFound with
    | 0, hFound =>
      have hEq : Captured.body_0 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (bundleDelimiterCorrect q hv).1⟩
    | 1, hFound =>
      have hEq : Captured.body_1 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (bundleKeyByteCorrect q hv).1⟩
    | 2, hFound =>
      have hEq : Captured.body_2 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (bundleValueByteCorrect q hv).1⟩
    | 3, hFound =>
      have hEq : Captured.body_3 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (chunkCorrect q hv).1⟩
    | 4, hFound =>
      have hEq : Captured.body_4 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (dateCorrect q hv).1⟩
    | 5, hFound =>
      have hEq : Captured.body_5 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (layerEndCorrect q hv).1⟩
    | 6, hFound =>
      have hEq : Captured.body_6 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (clampLevelCorrect q hv).1⟩
    | 7, hFound =>
      have hEq : Captured.body_7 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (directParentCorrect q hv).1⟩
    | 8, hFound =>
      have hEq : Captured.body_8 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexHighCorrect q hv).1⟩
    | 9, hFound =>
      have hEq : Captured.body_9 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (edgeCorrect q hv).1⟩
    | 10, hFound =>
      have hEq : Captured.body_10 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (selectOffsetCorrect q hv).1⟩
    | 11, hFound =>
      have hEq : Captured.body_11 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (timeHighCorrect q hv).1⟩
    | 12, hFound =>
      have hEq : Captured.body_12 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configKeyFirstCorrect q hv).1⟩
    | 13, hFound =>
      have hEq : Captured.body_13 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configKeyNameCorrect q hv).1⟩
    | 14, hFound =>
      have hEq : Captured.body_14 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configSectionNameCorrect q hv).1⟩
    | 15, hFound =>
      have hEq : Captured.body_15 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (dagCoveredCorrect q hv).1⟩
    | 16, hFound =>
      have hEq : Captured.body_16 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (dagCorrect q hv).1⟩
    | 17, hFound =>
      have hEq : Captured.body_17 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexAssumeValidCorrect q hv).1⟩
    | 18, hFound =>
      have hEq : Captured.body_18 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (entryCorrect q hv).1⟩
    | 19, hFound =>
      have hEq : Captured.body_19 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexExtendedCorrect q hv).1⟩
    | 20, hFound =>
      have hEq : Captured.body_20 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (optionalExtensionCorrect q hv).1⟩
    | 21, hFound =>
      have hEq : Captured.body_21 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexStageCorrect q hv).1⟩
    | 22, hFound =>
      have hEq : Captured.body_22 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeBinaryCorrect q hv).1⟩
    | 23, hFound =>
      have hEq : Captured.body_23 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeChoiceCorrect q hv).1⟩
    | 24, hFound =>
      have hEq : Captured.body_24 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeSpaceCorrect q hv).1⟩
    | 25, hFound =>
      have hEq : Captured.body_25 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (objectSizeDigitCorrect q hv).1⟩
    | 26, hFound =>
      have hEq : Captured.body_26 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (identityForbiddenCorrect q hv).1⟩
    | 27, hFound =>
      have hEq : Captured.body_27 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (reflogMessageCorrect q hv).1⟩
    | 28, hFound =>
      have hEq : Captured.body_28 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (decimalCorrect q hv).1⟩
    | 29, hFound =>
      have hEq : Captured.body_29 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (oidCorrect q hv).1⟩
    | 30, hFound =>
      have hEq : Captured.body_30 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (oidDigitCorrect q hv).1⟩
    | 31, hFound =>
      have hEq : Captured.body_31 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (deltaCorrect q hv).1⟩
    | 32, hFound =>
      have hEq : Captured.body_32 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (offsetCorrect q hv).1⟩
    | 33, hFound =>
      have hEq : Captured.body_33 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sizeCorrect q hv).1⟩
    | 34, hFound =>
      have hEq : Captured.body_34 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (copySpanCorrect q hv).1⟩
    | 35, hFound =>
      have hEq : Captured.body_35 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (insertOpcodeCorrect q hv).1⟩
    | 36, hFound =>
      have hEq : Captured.body_36 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packTypeCorrect q hv).1⟩
    | 37, hFound =>
      have hEq : Captured.body_37 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (commitSavingsCorrect q hv).1⟩
    | 38, hFound =>
      have hEq : Captured.body_38 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (crossPathSlackCorrect q hv).1⟩
    | 39, hFound =>
      have hEq : Captured.body_39 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (windowBoundCorrect q hv).1⟩
    | 40, hFound =>
      have hEq : Captured.body_40 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (emitKindSlotCorrect q hv).1⟩
    | 41, hFound =>
      have hEq : Captured.body_41 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (versionCharCorrect q hv).1⟩
    | 42, hFound =>
      have hEq : Captured.body_42 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packSizeNibbleCorrect q hv).1⟩
    | 43, hFound =>
      have hEq : Captured.body_43 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (validSizeShiftCorrect q hv).1⟩
    | 44, hFound =>
      have hEq : Captured.body_44 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packContinuesCorrect q hv).1⟩
    | 45, hFound =>
      have hEq : Captured.body_45 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packDigitCorrect q hv).1⟩
    | 46, hFound =>
      have hEq : Captured.body_46 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (pathCorrect q hv).1⟩
    | 47, hFound =>
      have hEq : Captured.body_47 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (forbiddenComponentCorrect q hv).1⟩
    | 48, hFound =>
      have hEq : Captured.body_48 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packetLengthCorrect q hv).1⟩
    | 49, hFound =>
      have hEq : Captured.body_49 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packetCorrect q hv).1⟩
    | 50, hFound =>
      have hEq : Captured.body_50 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (refnameCorrect q hv).1⟩
    | 51, hFound =>
      have hEq : Captured.body_51 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (leadingDotCorrect q hv).1⟩
    | 52, hFound =>
      have hEq : Captured.body_52 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (continuationValueCorrect q hv).1⟩
    | 53, hFound =>
      have hEq : Captured.body_53 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (restartCorrect q hv).1⟩
    | 54, hFound =>
      have hEq : Captured.body_54 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (valueTagCorrect q hv).1⟩
    | 55, hFound =>
      have hEq : Captured.body_55 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (continuationCorrect q hv).1⟩
    | 56, hFound =>
      have hEq : Captured.body_56 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (digitCorrect q hv).1⟩
    | 57, hFound =>
      have hEq : Captured.body_57 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (resolveUndoTerminatorCorrect q hv).1⟩
    | 58, hFound =>
      have hEq : Captured.body_58 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (resolveUndoModeDigitCorrect q hv).1⟩
    | 59, hFound =>
      have hEq : Captured.body_59 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshFirstCorrect q hv).1⟩
    | 60, hFound =>
      have hEq : Captured.body_60 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshNameCorrect q hv).1⟩
    | 61, hFound =>
      have hEq : Captured.body_61 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshPathCorrect q hv).1⟩
    | 62, hFound =>
      have hEq : Captured.body_62 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshQuoteCorrect q hv).1⟩
    | 63, hFound =>
      have hEq : Captured.body_63 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (doublePaddingCorrect q hv).1⟩
    | 64, hFound =>
      have hEq : Captured.body_64 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshsigPaddingCorrect q hv).1⟩
    | 65, hFound =>
      have hEq : Captured.body_65 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshsigVersionCorrect q hv).1⟩
    | 66, hFound =>
      have hEq : Captured.body_66 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (capabilityKeyByteCorrect q hv).1⟩
    | 67, hFound =>
      have hEq : Captured.body_67 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (pushSchemeCorrect q hv).1⟩
    | 68, hFound =>
      have hEq : Captured.body_68 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (serverOptionByteCorrect q hv).1⟩
    | 69, hFound =>
      have hEq : Captured.body_69 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (shallowRevisionByteCorrect q hv).1⟩
    | 70, hFound =>
      have hEq : Captured.body_70 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (urlByteCorrect q hv).1⟩
    | 71, hFound =>
      have hEq : Captured.body_71 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (treeEntryCorrect q hv).1⟩
    | 72, hFound =>
      have hEq : Captured.body_72 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (treeModeSeparatorCorrect q hv).1⟩
    | 73, hFound =>
      have hEq : Captured.body_73 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (treeNameTerminatorCorrect q hv).1⟩
    | 74, hFound =>
      have hEq : Captured.body_74 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sortSuffixCorrect q hv).1⟩
    | 75, hFound =>
      have hEq : Captured.body_75 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (userExecutableCorrect q hv).1⟩
    | 76, hFound =>
      have hEq : Captured.body_76 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (writeNeedsHeadLockCorrect q hv).1⟩
    | 77, hFound =>
      have hEq : Captured.body_77 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (requiresHeadMatchCorrect q hv).1⟩
    | _ + 78, hFound => cases hFound
  · exact ⟨⟨0, Captured.body_0, rfl, rfl, fun q h => (bundleDelimiterCorrect q h).2⟩,
      ⟨1, Captured.body_1, rfl, rfl, fun q h => (bundleKeyByteCorrect q h).2⟩,
      ⟨2, Captured.body_2, rfl, rfl, fun q h => (bundleValueByteCorrect q h).2⟩,
      ⟨3, Captured.body_3, rfl, rfl, fun q h => (chunkCorrect q h).2⟩,
      ⟨4, Captured.body_4, rfl, rfl, fun q h => (dateCorrect q h).2⟩,
      ⟨5, Captured.body_5, rfl, rfl, fun q h => (layerEndCorrect q h).2⟩,
      ⟨6, Captured.body_6, rfl, rfl, fun q h => (clampLevelCorrect q h).2⟩,
      ⟨7, Captured.body_7, rfl, rfl, fun q h => (directParentCorrect q h).2⟩,
      ⟨8, Captured.body_8, rfl, rfl, fun q h => (indexHighCorrect q h).2⟩,
      ⟨9, Captured.body_9, rfl, rfl, fun q h => (edgeCorrect q h).2⟩,
      ⟨10, Captured.body_10, rfl, rfl, fun q h => (selectOffsetCorrect q h).2⟩,
      ⟨11, Captured.body_11, rfl, rfl, fun q h => (timeHighCorrect q h).2⟩,
      ⟨12, Captured.body_12, rfl, rfl, fun q h => (configKeyFirstCorrect q h).2⟩,
      ⟨13, Captured.body_13, rfl, rfl, fun q h => (configKeyNameCorrect q h).2⟩,
      ⟨14, Captured.body_14, rfl, rfl, fun q h => (configSectionNameCorrect q h).2⟩,
      ⟨15, Captured.body_15, rfl, rfl, fun q h => (dagCoveredCorrect q h).2⟩,
      ⟨16, Captured.body_16, rfl, rfl, fun q h => (dagCorrect q h).2⟩,
      ⟨17, Captured.body_17, rfl, rfl, fun q h => (indexAssumeValidCorrect q h).2⟩,
      ⟨18, Captured.body_18, rfl, rfl, fun q h => (entryCorrect q h).2⟩,
      ⟨19, Captured.body_19, rfl, rfl, fun q h => (indexExtendedCorrect q h).2⟩,
      ⟨20, Captured.body_20, rfl, rfl, fun q h => (optionalExtensionCorrect q h).2⟩,
      ⟨21, Captured.body_21, rfl, rfl, fun q h => (indexStageCorrect q h).2⟩,
      ⟨22, Captured.body_22, rfl, rfl, fun q h => (mergeBinaryCorrect q h).2⟩,
      ⟨23, Captured.body_23, rfl, rfl, fun q h => (mergeChoiceCorrect q h).2⟩,
      ⟨24, Captured.body_24, rfl, rfl, fun q h => (mergeSpaceCorrect q h).2⟩,
      ⟨25, Captured.body_25, rfl, rfl, fun q h => (objectSizeDigitCorrect q h).2⟩,
      ⟨26, Captured.body_26, rfl, rfl, fun q h => (identityForbiddenCorrect q h).2⟩,
      ⟨27, Captured.body_27, rfl, rfl, fun q h => (reflogMessageCorrect q h).2⟩,
      ⟨28, Captured.body_28, rfl, rfl, fun q h => (decimalCorrect q h).2⟩,
      ⟨29, Captured.body_29, rfl, rfl, fun q h => (oidCorrect q h).2⟩,
      ⟨30, Captured.body_30, rfl, rfl, fun q h => (oidDigitCorrect q h).2⟩,
      ⟨31, Captured.body_31, rfl, rfl, fun q h => (deltaCorrect q h).2⟩,
      ⟨32, Captured.body_32, rfl, rfl, fun q h => (offsetCorrect q h).2⟩,
      ⟨33, Captured.body_33, rfl, rfl, fun q h => (sizeCorrect q h).2⟩,
      ⟨34, Captured.body_34, rfl, rfl, fun q h => (copySpanCorrect q h).2⟩,
      ⟨35, Captured.body_35, rfl, rfl, fun q h => (insertOpcodeCorrect q h).2⟩,
      ⟨36, Captured.body_36, rfl, rfl, fun q h => (packTypeCorrect q h).2⟩,
      ⟨37, Captured.body_37, rfl, rfl, fun q h => (commitSavingsCorrect q h).2⟩,
      ⟨38, Captured.body_38, rfl, rfl, fun q h => (crossPathSlackCorrect q h).2⟩,
      ⟨39, Captured.body_39, rfl, rfl, fun q h => (windowBoundCorrect q h).2⟩,
      ⟨40, Captured.body_40, rfl, rfl, fun q h => (emitKindSlotCorrect q h).2⟩,
      ⟨41, Captured.body_41, rfl, rfl, fun q h => (versionCharCorrect q h).2⟩,
      ⟨42, Captured.body_42, rfl, rfl, fun q h => (packSizeNibbleCorrect q h).2⟩,
      ⟨43, Captured.body_43, rfl, rfl, fun q h => (validSizeShiftCorrect q h).2⟩,
      ⟨44, Captured.body_44, rfl, rfl, fun q h => (packContinuesCorrect q h).2⟩,
      ⟨45, Captured.body_45, rfl, rfl, fun q h => (packDigitCorrect q h).2⟩,
      ⟨46, Captured.body_46, rfl, rfl, fun q h => (pathCorrect q h).2⟩,
      ⟨47, Captured.body_47, rfl, rfl, fun q h => (forbiddenComponentCorrect q h).2⟩,
      ⟨48, Captured.body_48, rfl, rfl, fun q h => (packetLengthCorrect q h).2⟩,
      ⟨49, Captured.body_49, rfl, rfl, fun q h => (packetCorrect q h).2⟩,
      ⟨50, Captured.body_50, rfl, rfl, fun q h => (refnameCorrect q h).2⟩,
      ⟨51, Captured.body_51, rfl, rfl, fun q h => (leadingDotCorrect q h).2⟩,
      ⟨52, Captured.body_52, rfl, rfl, fun q h => (continuationValueCorrect q h).2⟩,
      ⟨53, Captured.body_53, rfl, rfl, fun q h => (restartCorrect q h).2⟩,
      ⟨54, Captured.body_54, rfl, rfl, fun q h => (valueTagCorrect q h).2⟩,
      ⟨55, Captured.body_55, rfl, rfl, fun q h => (continuationCorrect q h).2⟩,
      ⟨56, Captured.body_56, rfl, rfl, fun q h => (digitCorrect q h).2⟩,
      ⟨57, Captured.body_57, rfl, rfl, fun q h => (resolveUndoTerminatorCorrect q h).2⟩,
      ⟨58, Captured.body_58, rfl, rfl, fun q h => (resolveUndoModeDigitCorrect q h).2⟩,
      ⟨59, Captured.body_59, rfl, rfl, fun q h => (sshFirstCorrect q h).2⟩,
      ⟨60, Captured.body_60, rfl, rfl, fun q h => (sshNameCorrect q h).2⟩,
      ⟨61, Captured.body_61, rfl, rfl, fun q h => (sshPathCorrect q h).2⟩,
      ⟨62, Captured.body_62, rfl, rfl, fun q h => (sshQuoteCorrect q h).2⟩,
      ⟨63, Captured.body_63, rfl, rfl, fun q h => (doublePaddingCorrect q h).2⟩,
      ⟨64, Captured.body_64, rfl, rfl, fun q h => (sshsigPaddingCorrect q h).2⟩,
      ⟨65, Captured.body_65, rfl, rfl, fun q h => (sshsigVersionCorrect q h).2⟩,
      ⟨66, Captured.body_66, rfl, rfl, fun q h => (capabilityKeyByteCorrect q h).2⟩,
      ⟨67, Captured.body_67, rfl, rfl, fun q h => (pushSchemeCorrect q h).2⟩,
      ⟨68, Captured.body_68, rfl, rfl, fun q h => (serverOptionByteCorrect q h).2⟩,
      ⟨69, Captured.body_69, rfl, rfl, fun q h => (shallowRevisionByteCorrect q h).2⟩,
      ⟨70, Captured.body_70, rfl, rfl, fun q h => (urlByteCorrect q h).2⟩,
      ⟨71, Captured.body_71, rfl, rfl, fun q h => (treeEntryCorrect q h).2⟩,
      ⟨72, Captured.body_72, rfl, rfl, fun q h => (treeModeSeparatorCorrect q h).2⟩,
      ⟨73, Captured.body_73, rfl, rfl, fun q h => (treeNameTerminatorCorrect q h).2⟩,
      ⟨74, Captured.body_74, rfl, rfl, fun q h => (sortSuffixCorrect q h).2⟩,
      ⟨75, Captured.body_75, rfl, rfl, fun q h => (userExecutableCorrect q h).2⟩,
      ⟨76, Captured.body_76, rfl, rfl, fun q h => (writeNeedsHeadLockCorrect q h).2⟩,
      ⟨77, Captured.body_77, rfl, rfl, fun q h => (requiresHeadMatchCorrect q h).2⟩⟩

end Proof
