/-!
# The router's fees and settlement

Machine-checked proofs about `credited_input`, `fees`, `settlement` and `output_integrator`
in `src/lib.rs`, for every possible input. The router charges every swap with this code. The
definitions follow the Rust line by line, with `Nat` for the integers and `none` where a
checked operation fails. No dependencies: check with `lean Settlement.lean`, which prints
nothing but the axioms used.
-/

namespace Settlement

/-- `2^64`: a `u64` is a number below it. -/
abbrev M : Nat := 2 ^ 64
/-- `BPS_DENOMINATOR`. -/
abbrev D : Nat := 10000

/-! ## Integer operations -/

def checkedMul (a b : Nat) : Option Nat := if a * b < M then some (a * b) else none
def checkedAdd (a b : Nat) : Option Nat := if a + b < M then some (a + b) else none

/-- `div_ceil`. -/
def ceilDiv (n d : Nat) : Nat := n / d + if n % d > 0 then 1 else 0

/-- `ceilDiv n d` is the least number whose `d`-fold covers `n`. -/
theorem ceilDiv_covers (n d : Nat) (hd : 0 < d) : n ≤ ceilDiv n d * d := by
  have h := Nat.div_add_mod n d
  have hm := Nat.mod_lt n hd
  unfold ceilDiv
  rw [Nat.add_mul, Nat.mul_comm (n / d)]
  split <;> omega

theorem ceilDiv_least (n d z : Nat) (hd : 0 < d) (h : n ≤ z * d) : ceilDiv n d ≤ z := by
  unfold ceilDiv
  split
  · have : n / d < z := by
      rw [Nat.div_lt_iff_lt_mul hd]
      apply Nat.lt_of_le_of_ne h
      intro e
      have : n % d = 0 := by rw [e]; exact Nat.mul_mod_left z d
      omega
    omega
  · exact Nat.div_le_of_le_mul (by rw [Nat.mul_comm]; exact h)

theorem ceilDiv_shift (k m d : Nat) (hd : 0 < d) :
    ceilDiv (d * k + m) d = k + ceilDiv m d := by
  unfold ceilDiv
  rw [Nat.mul_add_div hd, Nat.mul_add_mod]
  omega

theorem ceilDiv_mono (n m d : Nat) (hd : 0 < d) (h : n ≤ m) : ceilDiv n d ≤ ceilDiv m d :=
  ceilDiv_least _ _ _ hd (Nat.le_trans h (ceilDiv_covers m d hd))

theorem ceilDiv_pos (n d : Nat) (hd : 0 < d) (h : 0 < n) : 0 < ceilDiv n d := by
  have := ceilDiv_covers n d hd
  apply Nat.pos_of_ne_zero
  intro e
  rw [e, Nat.zero_mul] at this
  omega

theorem ceilDiv_add (n m d : Nat) (hd : 0 < d) :
    ceilDiv (n + m) d ≤ ceilDiv n d + ceilDiv m d := by
  apply ceilDiv_least _ _ _ hd
  have := ceilDiv_covers n d hd
  have := ceilDiv_covers m d hd
  rw [Nat.add_mul]
  omega

/-! ## Fees -/

/-- `fees::ceil_bps`. -/
def ceilBps (amount bps : Nat) : Option Nat :=
  let q := amount / D
  let r := amount % D
  let bq := bps / D
  let br := bps % D
  (checkedMul q bps).bind fun whole =>
  (checkedMul r bq).bind fun middle =>
  (checkedAdd whole middle).bind fun sum =>
  checkedAdd sum (ceilDiv (r * br) D)

/-- The one product `ceil_bps` doesn't check can't overflow. -/
theorem rest_fits (amount bps : Nat) : amount % D * (bps % D) < M := by
  have h1 : amount % D ≤ D := Nat.le_of_lt (Nat.mod_lt _ (by decide))
  have h2 : bps % D ≤ D := Nat.le_of_lt (Nat.mod_lt _ (by decide))
  exact Nat.lt_of_le_of_lt (Nat.mul_le_mul h1 h2) (by decide)

/-- **`ceil_bps` is exact:** `amount × bps / 10,000` rounded up, refused only when that isn't
a `u64`. -/
theorem ceilBps_exact (amount bps : Nat) :
    ceilBps amount bps =
      if ceilDiv (amount * bps) D < M then some (ceilDiv (amount * bps) D) else none := by
  have split : amount * bps
      = D * (amount / D * bps + amount % D * (bps / D)) + amount % D * (bps % D) := by
    have ha := (Nat.div_add_mod amount D).symm
    have hb := (Nat.div_add_mod bps D).symm
    generalize amount / D = q at *
    generalize amount % D = r at *
    generalize bps / D = bq at *
    generalize bps % D = br at *
    have e : r * bps = D * (r * bq) + r * br := by
      rw [hb, Nat.mul_add, Nat.mul_left_comm]
    rw [ha, Nat.add_mul, Nat.mul_add, e, Nat.mul_assoc, Nat.add_assoc]
  rw [split, ceilDiv_shift _ _ _ (by decide)]
  unfold ceilBps checkedMul checkedAdd
  simp only
  generalize amount / D * bps = a
  generalize amount % D * (bps / D) = b
  generalize ceilDiv (amount % D * (bps % D)) D = c
  by_cases h1 : a < M <;> by_cases h2 : b < M <;> by_cases h3 : a + b < M <;>
    simp [h1, h2, h3] <;> omega

/-- `fees::pipeline_fee`: 25 basis points. The `expect` in it is `pipelineFee_exact`. -/
def pipelineFee (n : Nat) : Nat := (ceilBps n 25).getD 0

/-- Pipeline's fee is never refused, and is exactly 0.25% rounded up. -/
theorem pipelineFee_exact (n : Nat) (h : n < M) :
    ceilBps n 25 = some (pipelineFee n) ∧ pipelineFee n = ceilDiv (n * 25) D := by
  have fits : ceilDiv (n * 25) D < M :=
    Nat.lt_of_le_of_lt (ceilDiv_least _ _ n (by decide) (Nat.mul_le_mul_left n (by decide))) h
  unfold pipelineFee
  rw [ceilBps_exact]
  simp [fits]

/-- It is at most the amount, and nobody trades for free: any amount pays something. -/
theorem pipelineFee_bounds (n : Nat) (h : n < M) :
    pipelineFee n ≤ n ∧ (0 < n → 0 < pipelineFee n) := by
  rw [(pipelineFee_exact n h).2]
  exact ⟨ceilDiv_least _ _ n (by decide) (Nat.mul_le_mul_left n (by decide)),
    fun hn => ceilDiv_pos _ _ (by decide) (by omega)⟩

/-- **Splitting a trade never lowers its fee.** -/
theorem pipelineFee_split (a b : Nat) (h : a + b < M) :
    pipelineFee (a + b) ≤ pipelineFee a + pipelineFee b := by
  rw [(pipelineFee_exact _ h).2, (pipelineFee_exact a (by omega)).2,
    (pipelineFee_exact b (by omega)).2, Nat.add_mul]
  exact ceilDiv_add _ _ _ (by decide)

/-- `fees::max_total_spend`. -/
def maxTotalSpend (sent bps : Nat) : Option Nat :=
  (ceilBps sent bps).bind fun integrator =>
  (checkedAdd sent (pipelineFee sent)).bind fun sum =>
  checkedAdd sum integrator

theorem maxTotalSpend_exact (sent bps : Nat) (h : sent < M) :
    maxTotalSpend sent bps =
      let total := sent + ceilDiv (sent * 25) D + ceilDiv (sent * bps) D
      if total < M then some total else none := by
  unfold maxTotalSpend checkedAdd
  rw [ceilBps_exact, (pipelineFee_exact sent h).2]
  simp only
  generalize ceilDiv (sent * 25) D = a
  generalize ceilDiv (sent * bps) D = b
  by_cases h1 : b < M <;> by_cases h2 : sent + a < M <;> simp [h1, h2] <;> omega

/-- The loop of `fees::amount_for_budget`. -/
def stepDown (budget bps : Nat) : Nat → Nat
  | 0 => 0
  | a + 1 =>
    match maxTotalSpend (a + 1) bps with
    | some total => if total ≤ budget then a + 1 else stepDown budget bps a
    | none => stepDown budget bps a

/-- `fees::amount_for_budget`. -/
def amountForBudget (budget bps : Nat) : Nat :=
  stepDown budget bps (budget * D / (D + 25 + bps) % M)

/-- `amount` can be sent, fees included, for at most `budget`. -/
def Affordable (budget bps amount : Nat) : Prop :=
  ∃ total, maxTotalSpend amount bps = some total ∧ total ≤ budget

theorem stepDown_spec (budget bps start : Nat) :
    Affordable budget bps (stepDown budget bps start) ∧
      ∀ z, z ≤ start → Affordable budget bps z → z ≤ stepDown budget bps start := by
  induction start with
  | zero =>
    refine ⟨⟨0, ?_, Nat.zero_le _⟩, fun z hz _ => hz⟩
    rw [stepDown, maxTotalSpend_exact _ _ (by decide)]
    simp [ceilDiv]
  | succ a ih =>
    have skip : ¬ Affordable budget bps (a + 1) →
        ∀ z, z ≤ a + 1 → Affordable budget bps z → z ≤ stepDown budget bps a := by
      intro no z hz ok
      apply ih.2 z _ ok
      apply Nat.le_of_lt_succ
      apply Nat.lt_of_le_of_ne hz
      intro e
      exact no (e ▸ ok)
    unfold stepDown
    split
    · rename_i total e
      split
      · exact ⟨⟨total, e, by assumption⟩, fun z hz _ => hz⟩
      · refine ⟨ih.1, skip ?_⟩
        rintro ⟨t, e', le⟩
        rw [e] at e'
        cases e'
        omega
    · rename_i e
      refine ⟨ih.1, skip ?_⟩
      rintro ⟨t, e', _⟩
      rw [e] at e'
      cases e'

/-- **`amount_for_budget` is right:** its answer costs at most the budget with both fees, and
no larger amount does. -/
theorem amountForBudget_spec (budget bps : Nat) (hb : budget < M) :
    Affordable budget bps (amountForBudget budget bps) ∧
      ∀ z, z < M → Affordable budget bps z → z ≤ amountForBudget budget bps := by
  have hrate : 0 < D + 25 + bps := by omega
  have small : budget * D / (D + 25 + bps) < M := by
    apply Nat.lt_of_le_of_lt _ hb
    apply Nat.div_le_of_le_mul
    rw [Nat.mul_comm]
    exact Nat.mul_le_mul_right _ (by omega)
  unfold amountForBudget
  rw [Nat.mod_eq_of_lt small]
  obtain ⟨ok, largest⟩ := stepDown_spec budget bps (budget * D / (D + 25 + bps))
  refine ⟨ok, fun z hz aff => largest z ?_ aff⟩
  obtain ⟨total, e, le⟩ := aff
  rw [maxTotalSpend_exact _ _ hz] at e
  simp only at e
  split at e
  · cases e
    rw [Nat.le_div_iff_mul_le hrate]
    have h1 := ceilDiv_covers (z * 25) D (by decide)
    have h2 := ceilDiv_covers (z * bps) D (by decide)
    have h3 := Nat.mul_le_mul_right D le
    rw [Nat.add_mul, Nat.add_mul] at h3
    rw [Nat.mul_add, Nat.mul_add]
    omega
  · cases e

/-! ## What a strategy credits -/

/-- `credited_input`. -/
def creditedInput (balance reserve sent : Nat) : Nat := min (balance - reserve) sent

/-- Crediting never counts more than the router sent, nor more than the vault really holds
beyond the reserve, so a reserve that adds it stays covered by the vault. -/
theorem creditedInput_safe (balance reserve sent : Nat) (h : reserve ≤ balance) :
    creditedInput balance reserve sent ≤ sent ∧
      reserve + creditedInput balance reserve sent ≤ balance := by
  unfold creditedInput
  omega

/-! ## Settlement -/

/-- `settlement::Measured`. -/
structure Measured where
  inputBefore : Nat
  inputAfter : Nat
  outputBefore : Nat
  outputAfter : Nat
  vaultBefore : Nat
  vaultAfter : Nat

/-- `settlement::Settlement`. -/
structure Result where
  traderSpent : Nat
  received : Nat
  vaultKept : Nat
  netSent : Nat
  pipelineFee : Nat
  integratorFee : Nat

/-- `settlement::SettleError`. -/
inductive Error
  | insufficientOutput
  | spendLimitExceeded
  | outputWithoutInput
  | nothingSwapped
  | mathOverflow

/-- `settlement::settle`. Natural subtraction stops at 0, as `saturating_sub` does. -/
def settle (m : Measured) (amountIn minOut bps : Nat) : Except Error Result :=
  let traderSpent := m.inputBefore - m.inputAfter
  let received := m.outputAfter - m.outputBefore
  let vaultKept := m.vaultAfter - m.vaultBefore
  if received < minOut then .error .insufficientOutput
  else if traderSpent > amountIn then .error .spendLimitExceeded
  else
    let netSent := min (max traderSpent vaultKept) amountIn
    if netSent = 0 then
      .error (if received > 0 then .outputWithoutInput else .nothingSwapped)
    else
      match ceilBps netSent bps with
      | none => .error .mathOverflow
      | some integratorFee =>
        .ok ⟨traderSpent, received, vaultKept, netSent, pipelineFee netSent, integratorFee⟩

/-- `settlement::settle_fee_on_output`. -/
def settleFeeOnOutput (m : Measured) (amountIn minOut bps : Nat) : Except Error Result :=
  match settle m amountIn 0 bps with
  | .error e => .error e
  | .ok s =>
    let s := { s with pipelineFee := pipelineFee s.received }
    if s.received - s.pipelineFee < minOut then .error .insufficientOutput else .ok s

/-- `output_integrator::kept`. -/
def kept (s : Result) (feeOnOutput : Bool) : Option Nat :=
  let fee := if feeOnOutput then s.pipelineFee else 0
  if fee ≤ s.received then
    if s.integratorFee ≤ s.received - fee then some (s.received - fee - s.integratorFee) else none
  else none

/-- `output_integrator::settle`. -/
def settleIntegratorOnOutput (m : Measured) (amountIn minOut bps : Nat) (feeOnOutput : Bool) :
    Except Error Result :=
  match (if feeOnOutput then settleFeeOnOutput m amountIn 0 0 else settle m amountIn 0 0) with
  | .error e => .error e
  | .ok s =>
    match ceilBps s.received bps with
    | none => .error .insufficientOutput
    | some integratorFee =>
      let s := { s with integratorFee }
      match kept s feeOnOutput with
      | some k => if k ≥ minOut then .ok s else .error .insufficientOutput
      | none => .error .insufficientOutput

/-- What every settled swap satisfies, whichever side the fees are on: the trader parted with
at most `amount_in` before fees, and is charged for all they parted with and for all the
market kept (up to `amount_in`), which is never nothing. -/
structure Charged (m : Measured) (amountIn : Nat) (s : Result) : Prop where
  spent : s.traderSpent = m.inputBefore - m.inputAfter
  arrived : s.received = m.outputAfter - m.outputBefore
  limit : s.traderSpent ≤ amountIn
  positive : 0 < s.netSent
  atMost : s.netSent ≤ amountIn
  allSpent : s.traderSpent ≤ s.netSent
  allKept : min (m.vaultAfter - m.vaultBefore) amountIn ≤ s.netSent

theorem settle_inv {m : Measured} {amountIn minOut bps : Nat} {s : Result}
    (h : settle m amountIn minOut bps = .ok s) :
    Charged m amountIn s ∧ minOut ≤ s.received ∧ s.pipelineFee = pipelineFee s.netSent ∧
      ceilBps s.netSent bps = some s.integratorFee := by
  unfold settle at h
  simp only at h
  split at h
  · cases h
  · split at h
    · cases h
    · split at h
      · cases h
      · split at h
        · cases h
        · rename_i e
          cases h
          refine ⟨⟨rfl, rfl, ?_, ?_, ?_, ?_, ?_⟩, ?_, rfl, e⟩ <;> simp only <;> omega

/-- **Fees on the input.** Every swap that settles delivered the trader's minimum and pays
Pipeline exactly 0.25% of what was sent, rounded up and never 0. With both fees the trader
spends at most `max_total_spend(amount_in)`. -/
theorem settle_sound {m : Measured} {amountIn minOut bps : Nat} {s : Result}
    (ha : amountIn < M) (h : settle m amountIn minOut bps = .ok s) :
    Charged m amountIn s ∧ minOut ≤ s.received ∧
      s.pipelineFee = ceilDiv (s.netSent * 25) D ∧ 0 < s.pipelineFee ∧
      s.integratorFee = ceilDiv (s.netSent * bps) D ∧
      ∀ most, maxTotalSpend amountIn bps = some most →
        s.traderSpent + s.pipelineFee + s.integratorFee ≤ most := by
  obtain ⟨c, hmin, hfee, hint⟩ := settle_inv h
  have hnet : s.netSent < M := Nat.lt_of_le_of_lt c.atMost ha
  have hexact := (pipelineFee_exact _ hnet).2
  have hint' : s.integratorFee = ceilDiv (s.netSent * bps) D := by
    rw [ceilBps_exact] at hint
    split at hint
    · exact (Option.some.inj hint).symm
    · cases hint
  refine ⟨c, hmin, hfee.trans hexact, ?_, hint', ?_⟩
  · rw [hfee]; exact (pipelineFee_bounds _ hnet).2 c.positive
  · intro most e
    rw [maxTotalSpend_exact _ _ ha] at e
    simp only at e
    split at e
    · cases e
      have h1 := ceilDiv_mono _ _ D (by decide) (Nat.mul_le_mul_right 25 c.atMost)
      have h2 := ceilDiv_mono _ _ D (by decide) (Nat.mul_le_mul_right bps c.atMost)
      have := c.allSpent
      have := c.atMost
      rw [hfee, hexact, hint']
      omega
    · cases e

/-- Swaps are refused only for the reasons listed: `settle` accepts everything else. -/
theorem settle_complete (m : Measured) (amountIn minOut bps : Nat) (ha : amountIn < M)
    (hout : minOut ≤ m.outputAfter - m.outputBefore)
    (hspend : m.inputBefore - m.inputAfter ≤ amountIn)
    (hin : 0 < amountIn)
    (hsent : 0 < m.inputBefore - m.inputAfter ∨ 0 < m.vaultAfter - m.vaultBefore)
    (hbps : bps ≤ D) : ∃ s, settle m amountIn minOut bps = .ok s := by
  unfold settle
  simp only
  rw [ite_eq_right (by omega), ite_eq_right (by omega), ite_eq_right (by omega)]
  generalize hn : min (max _ _) amountIn = net
  have hnet : net ≤ amountIn := by omega
  have fits : ceilDiv (net * bps) D < M :=
    Nat.lt_of_le_of_lt (ceilDiv_least _ _ net (by decide) (Nat.mul_le_mul_left net hbps))
      (by omega)
  rw [ceilBps_exact, ite_eq_left fits]
  exact ⟨_, rfl⟩

theorem settleFeeOnOutput_inv {m : Measured} {amountIn minOut bps : Nat} {s : Result}
    (h : settleFeeOnOutput m amountIn minOut bps = .ok s) :
    Charged m amountIn s ∧ s.pipelineFee = pipelineFee s.received ∧
      minOut ≤ s.received - s.pipelineFee ∧ ceilBps s.netSent bps = some s.integratorFee := by
  unfold settleFeeOnOutput at h
  split at h
  · cases h
  · rename_i t e
    obtain ⟨c, _, _, hint⟩ := settle_inv e
    simp only at h
    split at h
    · cases h
    · cases h
      exact ⟨⟨c.spent, c.arrived, c.limit, c.positive, c.atMost, c.allSpent, c.allKept⟩, rfl,
        by simp only at *; omega, hint⟩

/-- **Pipeline's fee on the output.** It is exactly 0.25% of what arrived, rounded up, never
more than what arrived, and the trader's minimum holds after it. -/
theorem settleFeeOnOutput_sound {m : Measured} {amountIn minOut bps : Nat} {s : Result}
    (hout : m.outputAfter < M) (h : settleFeeOnOutput m amountIn minOut bps = .ok s) :
    Charged m amountIn s ∧ s.pipelineFee = ceilDiv (s.received * 25) D ∧
      s.pipelineFee ≤ s.received ∧ minOut ≤ s.received - s.pipelineFee := by
  obtain ⟨c, hfee, hmin, _⟩ := settleFeeOnOutput_inv h
  have hr : s.received < M := by have := c.arrived; omega
  refine ⟨c, hfee.trans (pipelineFee_exact _ hr).2, ?_, hmin⟩
  rw [hfee]
  exact (pipelineFee_bounds _ hr).1

theorem kept_adds_up {s : Result} {onOutput : Bool} {k : Nat} (h : kept s onOutput = some k) :
    k + s.integratorFee + (if onOutput then s.pipelineFee else 0) = s.received := by
  unfold kept at h
  simp only at h
  generalize (if onOutput = true then s.pipelineFee else 0) = fee at *
  split at h
  · split at h
    · have := Option.some.inj h
      omega
    · cases h
  · cases h

/-- **The integrator's fee on the output.** The fees taken there and what the trader keeps add
up to exactly what arrived, so they never reach what the trader held before, and what the
trader keeps is at least their minimum. -/
theorem settleIntegratorOnOutput_sound {m : Measured} {amountIn minOut bps : Nat}
    {onOutput : Bool} {s : Result}
    (h : settleIntegratorOnOutput m amountIn minOut bps onOutput = .ok s) :
    Charged m amountIn s ∧ s.integratorFee = ceilDiv (s.received * bps) D ∧
      s.pipelineFee = pipelineFee (if onOutput then s.received else s.netSent) ∧
      ∃ k, kept s onOutput = some k ∧ minOut ≤ k ∧
        k + s.integratorFee + (if onOutput then s.pipelineFee else 0) = s.received := by
  unfold settleIntegratorOnOutput at h
  split at h
  · cases h
  · rename_i t e
    have base : Charged m amountIn t ∧
        t.pipelineFee = pipelineFee (if onOutput then t.received else t.netSent) := by
      cases onOutput with
      | true => exact ⟨(settleFeeOnOutput_inv e).1, (settleFeeOnOutput_inv e).2.1⟩
      | false =>
        have e' : settle m amountIn 0 0 = .ok t := e
        exact ⟨(settle_inv e').1, (settle_inv e').2.2.1⟩
    obtain ⟨c, hfee⟩ := base
    split at h
    · cases h
    · rename_i fee ef
      simp only at h
      split at h
      · rename_i k ek
        split at h
        · cases h
          refine ⟨⟨c.spent, c.arrived, c.limit, c.positive, c.atMost, c.allSpent, c.allKept⟩,
            ?_, hfee, k, ek, by assumption, kept_adds_up ek⟩
          rw [ceilBps_exact] at ef
          split at ef
          · exact (Option.some.inj ef).symm
          · cases ef
        · cases h
      · cases h

-- Only Lean's standard axioms, and no `sorry`.
#print axioms ceilBps_exact
#print axioms pipelineFee_split
#print axioms amountForBudget_spec
#print axioms settle_sound
#print axioms settle_complete
#print axioms settleFeeOnOutput_sound
#print axioms settleIntegratorOnOutput_sound

end Settlement
