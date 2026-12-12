module
prelude
public import Expected
import Anneal.MirSymExec.V2
import Anneal.InitLemmas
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

-- This is the symbolic execution certificate. The subsequent theorem checks
-- the arithmetic independently against the unbounded addition in Specs.
private def positive : SymValV2 := .binOp .gt (.arg 1) (.conc (Specs.word 0))
private def fits : SymValV2 := .binOp .le (.arg 1) (.arg 0)
private def difference : SymValV2 := .binOp .sub (.arg 0) (.arg 1)
private def inRecords : SymValV2 := .binOp .ge difference (.conc (Specs.word 12))
private def deltaReturn (v : SymValV2) : SymTreeV2 := .ret u64Ty v [.checkVal v u64Ty]
private def deltaTree : SymTreeV2 :=
  let reject := deltaReturn (.conc (Specs.word 0))
  .splitBool positive [.checkVal positive .bool] reject
    (.splitBool fits [.checkVal fits .bool] reject
      (.splitBool inRecords [.checkVal difference u64Ty, .checkVal inRecords .bool]
        reject (deltaReturn difference)))

private theorem differenceEval {a d : Nat} (ha : a < 2^64) (hd : d < 2^64) (le : d ≤ a) :
    difference.eval [Specs.word a, Specs.word d] = some (Specs.word (a - d)) := by
  change valBinOp? .sub (Specs.word a) (Specs.word d) = _
  unfold valBinOp? Specs.word
  rw [evalBinOp_sub_unsigned_eq .i64 (by rw [wordBits ha]; exact ha)
        (by rw [wordBits hd]; exact hd), wordBits ha, wordBits hd]
  have eq : Nat.mod (a + (intWidthModulus .i64 - d)) (intWidthModulus .i64) = a - d := by
    change (a + (2^64 - d)) % 2^64 = a - d
    omega
  rw [eq]

private theorem deltaArithmetic (a d : Nat) (ha : a < 2^64) (hd : d < 2^64) :
    checkTree [Specs.word a, Specs.word d] (Specs.deltaBase a d) deltaTree = true := by
  let args := [Specs.word a, Specs.word d]
  have hp : positive.eval args = some (.bool (decide (0 < (d : Int)))) := by
    change some (Val.bool (decide (decodeScalar ⟨.i64, false, BitVec.ofNat 128 d⟩ > (0 : Int)))) = _
    rw [wordDecode hd]
  have hf : fits.eval args = some (.bool (decide ((d : Int) ≤ (a : Int)))) := by
    change some (Val.bool (decide (decodeScalar ⟨.i64, false, BitVec.ofNat 128 d⟩ ≤
      decodeScalar ⟨.i64, false, BitVec.ofNat 128 a⟩))) = _
    rw [wordDecode hd, wordDecode ha]
  have hb (b : Bool) : checkValV2 (.bool b) .bool = true := rfl
  have reject : checkTree args (Specs.word 0) (deltaReturn (.conc (Specs.word 0))) = true := rfl
  change checkTree args _ _ = true
  unfold deltaTree Specs.deltaBase
  cases (inferInstance : Decidable (0 < (d : Int))) with
  | isTrue pos =>
    cases (inferInstance : Decidable ((d : Int) ≤ (a : Int))) with
    | isTrue fit =>
      have hs : difference.eval args = some (Specs.word (a - d)) :=
        differenceEval ha hd (by omega)
      have hr : inRecords.eval args = some (.bool (decide (((a - d : Nat) : Int) ≥ 12))) := by
        rw [inRecords, SymValV2.eval_binOp, hs]
        change some (Val.bool (decide (decodeScalar ⟨.i64, false, BitVec.ofNat 128 (a-d)⟩ ≥ (12 : Int)))) = _
        rw [wordDecode (by omega)]
      have valid := wordValid (show a - d < 2^64 by omega)
      cases (inferInstance : Decidable (((a - d : Nat) : Int) ≥ 12)) with
      | isTrue enough =>
        rw [ite_eq_left (show 0 < d ∧ 12 + d ≤ a by omega)]
        have success : checkTree args (Specs.word (a-d)) (deltaReturn difference) = true := by
          simp only [deltaReturn, checkTree, checkObligations, hs, valid, Bool.true_and]
          change decide (ReturnKey.word (BitVec.ofNat 128 (a-d)) = .word (BitVec.ofNat 128 (a-d))) = true
          exact decide_eq_true rfl
        simp only [checkTree, checkObligations, hp, hf, hr, hs, pos, fit, enough, valid, hb,
          decide_true, Bool.true_and, success]
      | isFalse enough =>
        rw [ite_eq_right (show ¬(0 < d ∧ 12 + d ≤ a) by omega)]
        simp only [checkTree, checkObligations, hp, hf, hr, hs, pos, fit, enough, valid, hb,
          decide_true, decide_false, Bool.true_and, reject]
    | isFalse fit =>
      rw [ite_eq_right (show ¬(0 < d ∧ 12 + d ≤ a) by omega)]
      simp only [checkTree, checkObligations, hp, hf, pos, fit, hb,
        decide_true, decide_false, Bool.true_and, reject]
  | isFalse pos =>
    rw [ite_eq_right (show ¬(0 < d ∧ 12 + d ≤ a) by omega)]
    simp only [checkTree, checkObligations, hp, pos, hb, decide_false, Bool.true_and, reject]

private theorem deltaFunction {p : Program} {id : Nat} {body : Body}
    (hBody : Trusted.MirSemantics.getElem? p.bodies id = some body)
    (hAdm : BodyStaticAdmittedV2 p body = true)
    (hParams : (body.locals.drop 1).take body.argumentCount = [u64Ty, u64Ty])
    (hCount : body.argumentCount = 2)
    (hExec : symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 id body) [] = .ok deltaTree)
    (q : Query) (hValid : ValidEntryArgsV2 body q) :
    WellFormedV2 (entryProgForBody p id) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody p id) q (Specs.deltaBase a d) := by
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
    | _ + 2 => omega
  have hc : checkTree q.args (Specs.deltaBase a d) deltaTree = true := by
    rw [hArgs]; exact deltaArithmetic a d ha hd
  have h := symExecV2_exact_of_tree hBody hAdm hValid (by rw [hParams]; rfl) hLen hExec
      (fun _ _ hf => False.elim hf) (fun _ _ _ _ _ hf => False.elim hf)
      (checkTreeSound deltaTree hc)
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

private theorem edgeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_3 q) :
    WellFormedV2 (entryProgForBody Captured.program 3) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 3) q (Specs.terminalEdge n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem timeHighCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_4 q) :
    WellFormedV2 (entryProgForBody Captured.program 4) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 4) q (Specs.timeHigh n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configKeyFirstCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_5 q) :
    WellFormedV2 (entryProgForBody Captured.program 5) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 5) q (Specs.configKeyFirstByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configKeyNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_6 q) :
    WellFormedV2 (entryProgForBody Captured.program 6) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 6) q (Specs.configKeyNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem configSectionNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_7 q) :
    WellFormedV2 (entryProgForBody Captured.program 7) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 7) q (Specs.configSectionNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem dagCoveredCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_8 q) :
    WellFormedV2 (entryProgForBody Captured.program 8) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 8) q (Specs.dagCovered n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem dagCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_9 q) :
    WellFormedV2 (entryProgForBody Captured.program 9) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 9) q (Specs.bothTips n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexAssumeValidCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_10 q) :
    WellFormedV2 (entryProgForBody Captured.program 10) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 10) q (Specs.indexAssumeValid n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexExtendedCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_11 q) :
    WellFormedV2 (entryProgForBody Captured.program 11) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 11) q (Specs.indexExtended n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem optionalExtensionCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_12 q) :
    WellFormedV2 (entryProgForBody Captured.program 12) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 12) q (Specs.optionalExtension n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem indexStageCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_13 q) :
    WellFormedV2 (entryProgForBody Captured.program 13) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 13) q (Specs.indexStage n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeBinaryCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_14 q) :
    WellFormedV2 (entryProgForBody Captured.program 14) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 14) q (Specs.mergeBinary n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeChoiceCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_15 q) :
    WellFormedV2 (entryProgForBody Captured.program 15) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 15) q (Specs.mergeChoice n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem mergeSpaceCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_16 q) :
    WellFormedV2 (entryProgForBody Captured.program 16) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 16) q (Specs.mergeSpace n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem objectSizeDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_17 q) :
    WellFormedV2 (entryProgForBody Captured.program 17) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 17) q (Specs.objectSizeDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem identityForbiddenCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_18 q) :
    WellFormedV2 (entryProgForBody Captured.program 18) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 18) q (Specs.identityForbidden n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem reflogMessageCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_19 q) :
    WellFormedV2 (entryProgForBody Captured.program 19) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 19) q (Specs.reflogMessageByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem oidCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_20 q) :
    WellFormedV2 (entryProgForBody Captured.program 20) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 20) q (Specs.hex n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem oidDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_21 q) :
    WellFormedV2 (entryProgForBody Captured.program 21) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 21) q (Specs.oidDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

-- A changed bound must also fail this concrete semantic obligation. A
-- changed symbolic tree alone would be insufficient mutation evidence.
private noncomputable def checkDeltaBoundary (body : Body) : Bool :=
  match symExecTreeV2 body SymCutConfigV2.empty 128 (initSymFrameV2 22 body) [] with
  | .ok tree =>
    -- First record, self-reference, and subtraction wrapping to UINT64_MAX.
    [1, 0, 14].all fun d => checkTree [Specs.word 13, Specs.word d] (Specs.deltaBase 13 d) tree
  -- Only a semantic mismatch counts here. deltaCorrect independently
  -- requires successful symbolic execution on the unmutated body.
  | .error _ => true

private theorem deltaBoundary : checkDeltaBoundary Captured.body_22 = true := by rfl

private theorem deltaCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_22 q) :
    WellFormedV2 (entryProgForBody Captured.program 22) q ∧
      ∃ a d : Nat, a < 2^64 ∧ d < 2^64 ∧ q.args = [Specs.word a, Specs.word d] ∧
        Specs.returns (entryProgForBody Captured.program 22) q (Specs.deltaBase a d) :=
  deltaFunction (p := Captured.program) (id := 22) (body := Captured.body_22)
    rfl rfl rfl rfl (by rfl) q hValid

private theorem packTypeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_23 q) :
    WellFormedV2 (entryProgForBody Captured.program 23) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 23) q (Specs.packType n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packSizeNibbleCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_24 q) :
    WellFormedV2 (entryProgForBody Captured.program 24) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 24) q (Specs.packSizeNibble n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem validSizeShiftCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_25 q) :
    WellFormedV2 (entryProgForBody Captured.program 25) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 25) q (Specs.validSizeShift n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packContinuesCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_26 q) :
    WellFormedV2 (entryProgForBody Captured.program 26) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 26) q (Specs.packContinues n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_27 q) :
    WellFormedV2 (entryProgForBody Captured.program 27) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 27) q (Specs.packDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem pathCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_28 q) :
    WellFormedV2 (entryProgForBody Captured.program 28) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 28) q (Specs.lower n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem forbiddenComponentCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_29 q) :
    WellFormedV2 (entryProgForBody Captured.program 29) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 29) q (Specs.forbiddenComponent n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem packetCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_30 q) :
    WellFormedV2 (entryProgForBody Captured.program 30) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 30) q (Specs.packetDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem refnameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_31 q) :
    WellFormedV2 (entryProgForBody Captured.program 31) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 31) q (Specs.forbidden n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem leadingDotCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_32 q) :
    WellFormedV2 (entryProgForBody Captured.program 32) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 32) q (Specs.leadingDot n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem valueTagCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_33 q) :
    WellFormedV2 (entryProgForBody Captured.program 33) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 33) q (Specs.valueTag n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem continuationCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_34 q) :
    WellFormedV2 (entryProgForBody Captured.program 34) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 34) q (Specs.continuation n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem digitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_35 q) :
    WellFormedV2 (entryProgForBody Captured.program 35) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 35) q (Specs.base128Digit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem resolveUndoTerminatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_36 q) :
    WellFormedV2 (entryProgForBody Captured.program 36) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 36) q (Specs.resolveUndoTerminator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem resolveUndoModeDigitCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_37 q) :
    WellFormedV2 (entryProgForBody Captured.program 37) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 37) q (Specs.resolveUndoModeDigit n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshFirstCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_38 q) :
    WellFormedV2 (entryProgForBody Captured.program 38) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 38) q (Specs.sshFirstByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshNameCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_39 q) :
    WellFormedV2 (entryProgForBody Captured.program 39) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 39) q (Specs.sshNameByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshPathCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_40 q) :
    WellFormedV2 (entryProgForBody Captured.program 40) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 40) q (Specs.sshPathByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshQuoteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_41 q) :
    WellFormedV2 (entryProgForBody Captured.program 41) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 41) q (Specs.sshQuoteByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem doublePaddingCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_42 q) :
    WellFormedV2 (entryProgForBody Captured.program 42) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 42) q (Specs.doublePadding n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshsigPaddingCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_43 q) :
    WellFormedV2 (entryProgForBody Captured.program 43) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 43) q (Specs.sshsigPadding n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sshsigVersionCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_44 q) :
    WellFormedV2 (entryProgForBody Captured.program 44) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 44) q (Specs.sshsigVersion n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem capabilityKeyByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_45 q) :
    WellFormedV2 (entryProgForBody Captured.program 45) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 45) q (Specs.capabilityKeyByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem pushSchemeCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_46 q) :
    WellFormedV2 (entryProgForBody Captured.program 46) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 46) q (Specs.pushScheme n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem serverOptionByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_47 q) :
    WellFormedV2 (entryProgForBody Captured.program 47) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 47) q (Specs.serverOptionByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem shallowRevisionByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_48 q) :
    WellFormedV2 (entryProgForBody Captured.program 48) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 48) q (Specs.shallowRevisionByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem urlByteCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_49 q) :
    WellFormedV2 (entryProgForBody Captured.program 49) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 49) q (Specs.urlByte n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem treeModeSeparatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_50 q) :
    WellFormedV2 (entryProgForBody Captured.program 50) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 50) q (Specs.treeModeSeparator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem treeNameTerminatorCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_51 q) :
    WellFormedV2 (entryProgForBody Captured.program 51) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 51) q (Specs.treeNameTerminator n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem sortSuffixCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_52 q) :
    WellFormedV2 (entryProgForBody Captured.program 52) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 52) q (Specs.sortSuffix n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem writeNeedsHeadLockCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_53 q) :
    WellFormedV2 (entryProgForBody Captured.program 53) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 53) q (Specs.writeNeedsHeadLock n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

private theorem requiresHeadMatchCorrect (q : Query) (hValid : ValidEntryArgsV2 Captured.body_54 q) :
    WellFormedV2 (entryProgForBody Captured.program 54) q ∧
    ∃ n : Nat, n < 256 ∧ q.args = [Specs.byte n] ∧
      Specs.returns (entryProgForBody Captured.program 54) q (Specs.requiresHeadMatch n) :=
  byteFunction rfl rfl rfl rfl rfl (by rfl) q hValid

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
      exact ⟨hFound, rfl, fun q hv _ => (edgeCorrect q hv).1⟩
    | 4, hFound =>
      have hEq : Captured.body_4 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (timeHighCorrect q hv).1⟩
    | 5, hFound =>
      have hEq : Captured.body_5 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configKeyFirstCorrect q hv).1⟩
    | 6, hFound =>
      have hEq : Captured.body_6 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configKeyNameCorrect q hv).1⟩
    | 7, hFound =>
      have hEq : Captured.body_7 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (configSectionNameCorrect q hv).1⟩
    | 8, hFound =>
      have hEq : Captured.body_8 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (dagCoveredCorrect q hv).1⟩
    | 9, hFound =>
      have hEq : Captured.body_9 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (dagCorrect q hv).1⟩
    | 10, hFound =>
      have hEq : Captured.body_10 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexAssumeValidCorrect q hv).1⟩
    | 11, hFound =>
      have hEq : Captured.body_11 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexExtendedCorrect q hv).1⟩
    | 12, hFound =>
      have hEq : Captured.body_12 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (optionalExtensionCorrect q hv).1⟩
    | 13, hFound =>
      have hEq : Captured.body_13 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (indexStageCorrect q hv).1⟩
    | 14, hFound =>
      have hEq : Captured.body_14 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeBinaryCorrect q hv).1⟩
    | 15, hFound =>
      have hEq : Captured.body_15 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeChoiceCorrect q hv).1⟩
    | 16, hFound =>
      have hEq : Captured.body_16 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (mergeSpaceCorrect q hv).1⟩
    | 17, hFound =>
      have hEq : Captured.body_17 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (objectSizeDigitCorrect q hv).1⟩
    | 18, hFound =>
      have hEq : Captured.body_18 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (identityForbiddenCorrect q hv).1⟩
    | 19, hFound =>
      have hEq : Captured.body_19 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (reflogMessageCorrect q hv).1⟩
    | 20, hFound =>
      have hEq : Captured.body_20 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (oidCorrect q hv).1⟩
    | 21, hFound =>
      have hEq : Captured.body_21 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (oidDigitCorrect q hv).1⟩
    | 22, hFound =>
      have hEq : Captured.body_22 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (deltaCorrect q hv).1⟩
    | 23, hFound =>
      have hEq : Captured.body_23 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packTypeCorrect q hv).1⟩
    | 24, hFound =>
      have hEq : Captured.body_24 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packSizeNibbleCorrect q hv).1⟩
    | 25, hFound =>
      have hEq : Captured.body_25 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (validSizeShiftCorrect q hv).1⟩
    | 26, hFound =>
      have hEq : Captured.body_26 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packContinuesCorrect q hv).1⟩
    | 27, hFound =>
      have hEq : Captured.body_27 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packDigitCorrect q hv).1⟩
    | 28, hFound =>
      have hEq : Captured.body_28 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (pathCorrect q hv).1⟩
    | 29, hFound =>
      have hEq : Captured.body_29 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (forbiddenComponentCorrect q hv).1⟩
    | 30, hFound =>
      have hEq : Captured.body_30 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (packetCorrect q hv).1⟩
    | 31, hFound =>
      have hEq : Captured.body_31 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (refnameCorrect q hv).1⟩
    | 32, hFound =>
      have hEq : Captured.body_32 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (leadingDotCorrect q hv).1⟩
    | 33, hFound =>
      have hEq : Captured.body_33 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (valueTagCorrect q hv).1⟩
    | 34, hFound =>
      have hEq : Captured.body_34 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (continuationCorrect q hv).1⟩
    | 35, hFound =>
      have hEq : Captured.body_35 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (digitCorrect q hv).1⟩
    | 36, hFound =>
      have hEq : Captured.body_36 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (resolveUndoTerminatorCorrect q hv).1⟩
    | 37, hFound =>
      have hEq : Captured.body_37 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (resolveUndoModeDigitCorrect q hv).1⟩
    | 38, hFound =>
      have hEq : Captured.body_38 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshFirstCorrect q hv).1⟩
    | 39, hFound =>
      have hEq : Captured.body_39 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshNameCorrect q hv).1⟩
    | 40, hFound =>
      have hEq : Captured.body_40 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshPathCorrect q hv).1⟩
    | 41, hFound =>
      have hEq : Captured.body_41 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshQuoteCorrect q hv).1⟩
    | 42, hFound =>
      have hEq : Captured.body_42 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (doublePaddingCorrect q hv).1⟩
    | 43, hFound =>
      have hEq : Captured.body_43 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshsigPaddingCorrect q hv).1⟩
    | 44, hFound =>
      have hEq : Captured.body_44 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sshsigVersionCorrect q hv).1⟩
    | 45, hFound =>
      have hEq : Captured.body_45 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (capabilityKeyByteCorrect q hv).1⟩
    | 46, hFound =>
      have hEq : Captured.body_46 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (pushSchemeCorrect q hv).1⟩
    | 47, hFound =>
      have hEq : Captured.body_47 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (serverOptionByteCorrect q hv).1⟩
    | 48, hFound =>
      have hEq : Captured.body_48 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (shallowRevisionByteCorrect q hv).1⟩
    | 49, hFound =>
      have hEq : Captured.body_49 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (urlByteCorrect q hv).1⟩
    | 50, hFound =>
      have hEq : Captured.body_50 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (treeModeSeparatorCorrect q hv).1⟩
    | 51, hFound =>
      have hEq : Captured.body_51 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (treeNameTerminatorCorrect q hv).1⟩
    | 52, hFound =>
      have hEq : Captured.body_52 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (sortSuffixCorrect q hv).1⟩
    | 53, hFound =>
      have hEq : Captured.body_53 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (writeNeedsHeadLockCorrect q hv).1⟩
    | 54, hFound =>
      have hEq : Captured.body_54 = body := Option.some.inj hFound
      subst body
      exact ⟨hFound, rfl, fun q hv _ => (requiresHeadMatchCorrect q hv).1⟩
    | _ + 55, hFound => cases hFound
  · exact ⟨⟨0, Captured.body_0, rfl, rfl, fun q h => (bundleDelimiterCorrect q h).2⟩,
      ⟨1, Captured.body_1, rfl, rfl, fun q h => (bundleKeyByteCorrect q h).2⟩,
      ⟨2, Captured.body_2, rfl, rfl, fun q h => (bundleValueByteCorrect q h).2⟩,
      ⟨3, Captured.body_3, rfl, rfl, fun q h => (edgeCorrect q h).2⟩,
      ⟨4, Captured.body_4, rfl, rfl, fun q h => (timeHighCorrect q h).2⟩,
      ⟨5, Captured.body_5, rfl, rfl, fun q h => (configKeyFirstCorrect q h).2⟩,
      ⟨6, Captured.body_6, rfl, rfl, fun q h => (configKeyNameCorrect q h).2⟩,
      ⟨7, Captured.body_7, rfl, rfl, fun q h => (configSectionNameCorrect q h).2⟩,
      ⟨8, Captured.body_8, rfl, rfl, fun q h => (dagCoveredCorrect q h).2⟩,
      ⟨9, Captured.body_9, rfl, rfl, fun q h => (dagCorrect q h).2⟩,
      ⟨10, Captured.body_10, rfl, rfl, fun q h => (indexAssumeValidCorrect q h).2⟩,
      ⟨11, Captured.body_11, rfl, rfl, fun q h => (indexExtendedCorrect q h).2⟩,
      ⟨12, Captured.body_12, rfl, rfl, fun q h => (optionalExtensionCorrect q h).2⟩,
      ⟨13, Captured.body_13, rfl, rfl, fun q h => (indexStageCorrect q h).2⟩,
      ⟨14, Captured.body_14, rfl, rfl, fun q h => (mergeBinaryCorrect q h).2⟩,
      ⟨15, Captured.body_15, rfl, rfl, fun q h => (mergeChoiceCorrect q h).2⟩,
      ⟨16, Captured.body_16, rfl, rfl, fun q h => (mergeSpaceCorrect q h).2⟩,
      ⟨17, Captured.body_17, rfl, rfl, fun q h => (objectSizeDigitCorrect q h).2⟩,
      ⟨18, Captured.body_18, rfl, rfl, fun q h => (identityForbiddenCorrect q h).2⟩,
      ⟨19, Captured.body_19, rfl, rfl, fun q h => (reflogMessageCorrect q h).2⟩,
      ⟨20, Captured.body_20, rfl, rfl, fun q h => (oidCorrect q h).2⟩,
      ⟨21, Captured.body_21, rfl, rfl, fun q h => (oidDigitCorrect q h).2⟩,
      ⟨22, Captured.body_22, rfl, rfl, fun q h => (deltaCorrect q h).2⟩,
      ⟨23, Captured.body_23, rfl, rfl, fun q h => (packTypeCorrect q h).2⟩,
      ⟨24, Captured.body_24, rfl, rfl, fun q h => (packSizeNibbleCorrect q h).2⟩,
      ⟨25, Captured.body_25, rfl, rfl, fun q h => (validSizeShiftCorrect q h).2⟩,
      ⟨26, Captured.body_26, rfl, rfl, fun q h => (packContinuesCorrect q h).2⟩,
      ⟨27, Captured.body_27, rfl, rfl, fun q h => (packDigitCorrect q h).2⟩,
      ⟨28, Captured.body_28, rfl, rfl, fun q h => (pathCorrect q h).2⟩,
      ⟨29, Captured.body_29, rfl, rfl, fun q h => (forbiddenComponentCorrect q h).2⟩,
      ⟨30, Captured.body_30, rfl, rfl, fun q h => (packetCorrect q h).2⟩,
      ⟨31, Captured.body_31, rfl, rfl, fun q h => (refnameCorrect q h).2⟩,
      ⟨32, Captured.body_32, rfl, rfl, fun q h => (leadingDotCorrect q h).2⟩,
      ⟨33, Captured.body_33, rfl, rfl, fun q h => (valueTagCorrect q h).2⟩,
      ⟨34, Captured.body_34, rfl, rfl, fun q h => (continuationCorrect q h).2⟩,
      ⟨35, Captured.body_35, rfl, rfl, fun q h => (digitCorrect q h).2⟩,
      ⟨36, Captured.body_36, rfl, rfl, fun q h => (resolveUndoTerminatorCorrect q h).2⟩,
      ⟨37, Captured.body_37, rfl, rfl, fun q h => (resolveUndoModeDigitCorrect q h).2⟩,
      ⟨38, Captured.body_38, rfl, rfl, fun q h => (sshFirstCorrect q h).2⟩,
      ⟨39, Captured.body_39, rfl, rfl, fun q h => (sshNameCorrect q h).2⟩,
      ⟨40, Captured.body_40, rfl, rfl, fun q h => (sshPathCorrect q h).2⟩,
      ⟨41, Captured.body_41, rfl, rfl, fun q h => (sshQuoteCorrect q h).2⟩,
      ⟨42, Captured.body_42, rfl, rfl, fun q h => (doublePaddingCorrect q h).2⟩,
      ⟨43, Captured.body_43, rfl, rfl, fun q h => (sshsigPaddingCorrect q h).2⟩,
      ⟨44, Captured.body_44, rfl, rfl, fun q h => (sshsigVersionCorrect q h).2⟩,
      ⟨45, Captured.body_45, rfl, rfl, fun q h => (capabilityKeyByteCorrect q h).2⟩,
      ⟨46, Captured.body_46, rfl, rfl, fun q h => (pushSchemeCorrect q h).2⟩,
      ⟨47, Captured.body_47, rfl, rfl, fun q h => (serverOptionByteCorrect q h).2⟩,
      ⟨48, Captured.body_48, rfl, rfl, fun q h => (shallowRevisionByteCorrect q h).2⟩,
      ⟨49, Captured.body_49, rfl, rfl, fun q h => (urlByteCorrect q h).2⟩,
      ⟨50, Captured.body_50, rfl, rfl, fun q h => (treeModeSeparatorCorrect q h).2⟩,
      ⟨51, Captured.body_51, rfl, rfl, fun q h => (treeNameTerminatorCorrect q h).2⟩,
      ⟨52, Captured.body_52, rfl, rfl, fun q h => (sortSuffixCorrect q h).2⟩,
      ⟨53, Captured.body_53, rfl, rfl, fun q h => (writeNeedsHeadLockCorrect q h).2⟩,
      ⟨54, Captured.body_54, rfl, rfl, fun q h => (requiresHeadMatchCorrect q h).2⟩⟩

end Proof
