/-!
PipelineNxN.lean

Apache-2.0. Attribution: @staccoverflow / staccDOTsol.
Standalone zero-import Lean 4.37.1 proof file for the Pipeline strategy suite.

This file proves exact integer and Nat theorems for:
1. Toro PR #694 wrap/unwrap holder-protective floor invariant and toll waterfall.
2. SlotReferenceFee boundedness, bystander immunity, dust immunity, up/hit and down/time.
3. Geometric ReferralTree conservation and monotonic bind_seq cycle impossibility.
4. Fomo3D 60/30/10 split conservation and no-referrer equivalence.
5. BlenderVaults / delta-LP master split and 100x.broker 60/30/10 split conservation.
6. LST roundtrip non-amplification.
7. LP-Gobbler / lp-zap net plus fee conservation and outward tick coverage.
8. Gacha-VRF split conservation and ring live-seq bound.
9. SOLs4Rent 99/1 split conservation.
-/

/-! Shared small Nat arithmetic helpers. -/

theorem div_add_div_le (a b c : Nat) (hc : 0 < c) :
    a / c + b / c <= (a + b) / c := by
  have h := Nat.add_div (a := a) (b := b) (c := c) hc
  rw [h]
  by_cases hcarry : c <= a % c + b % c <;> simp [hcarry] <;> omega

theorem mul_div_10000_le_self (x r : Nat) (hr : r <= 10000) :
    x * r / 10000 <= x := by
  apply Nat.div_le_of_le_mul
  calc
    x * r <= x * 10000 := Nat.mul_le_mul_left x hr
    _ = 10000 * x := Nat.mul_comm x 10000

theorem floor_sum_two_le (a r1 r2 : Nat) (h : r1 + r2 <= 10000) :
    a * r1 / 10000 + a * r2 / 10000 <= a := by
  have hstep : a * r1 / 10000 + a * r2 / 10000 <=
      (a * r1 + a * r2) / 10000 :=
    div_add_div_le (a * r1) (a * r2) 10000 (by omega)
  have hnum : a * r1 + a * r2 = a * (r1 + r2) := by
    rw [Nat.mul_add]
  have hsmall : a * (r1 + r2) / 10000 <= a :=
    mul_div_10000_le_self a (r1 + r2) h
  rw [hnum] at hstep
  exact Nat.le_trans hstep hsmall

theorem floor_sum_three_le (a r1 r2 r3 : Nat)
    (h : r1 + r2 + r3 <= 10000) :
    a * r1 / 10000 + a * r2 / 10000 + a * r3 / 10000 <= a := by
  have h12 : a * r1 / 10000 + a * r2 / 10000 <=
      (a * r1 + a * r2) / 10000 :=
    div_add_div_le (a * r1) (a * r2) 10000 (by omega)
  have h123 : (a * r1 + a * r2) / 10000 + a * r3 / 10000 <=
      ((a * r1 + a * r2) + a * r3) / 10000 :=
    div_add_div_le (a * r1 + a * r2) (a * r3) 10000 (by omega)
  have hnum : (a * r1 + a * r2) + a * r3 = a * (r1 + r2 + r3) := by
    rw [<- Nat.mul_add a r1 r2]
    rw [<- Nat.mul_add a (r1 + r2) r3]
  have hsmall : a * (r1 + r2 + r3) / 10000 <= a :=
    mul_div_10000_le_self a (r1 + r2 + r3) h
  rw [hnum] at h123
  omega

/-! 1. Toro PR #694 wrap/unwrap holder protection and burn/POL toll. -/

def toroBurnPol (toll burnShareBps : Nat) : Nat × Nat :=
  let burn := toll * burnShareBps / 10000
  (burn, toll - burn)

theorem toro_burn_pol_eq_toll
    (toll burnShareBps : Nat) (hburnShare : burnShareBps <= 10000) :
    (toroBurnPol toll burnShareBps).1 +
      (toroBurnPol toll burnShareBps).2 = toll := by
  unfold toroBurnPol
  dsimp
  have hburn : toll * burnShareBps / 10000 <= toll :=
    mul_div_10000_le_self toll burnShareBps hburnShare
  omega

def toroWrapMinted (pricedIn supply escrow : Nat) : Nat :=
  if supply = 0 ∨ escrow = 0 then
    pricedIn
  else
    pricedIn * supply / escrow

theorem toro_wrap_holder_floor
    (escrow_before supply_before net_in toll : Nat)
    (hsupply : 0 < supply_before) (hescrow : 0 < escrow_before)
    (_htoll : toll <= net_in) :
    let minted := toroWrapMinted (net_in - toll) supply_before escrow_before
    let escrow_after := escrow_before + net_in
    let supply_after := supply_before + minted
    escrow_after * supply_before >= escrow_before * supply_after := by
  have hcond : ¬ (supply_before = 0 ∨ escrow_before = 0) := by
    intro hzero
    cases hzero with
    | inl hs => exact Nat.ne_of_gt hsupply hs
    | inr he => exact Nat.ne_of_gt hescrow he
  unfold toroWrapMinted
  rw [ite_eq_right hcond]
  dsimp
  let minted := (net_in - toll) * supply_before / escrow_before
  have hminted : escrow_before * minted <= (net_in - toll) * supply_before :=
    Nat.mul_div_le ((net_in - toll) * supply_before) escrow_before
  have hpriced : (net_in - toll) * supply_before <= net_in * supply_before :=
    Nat.mul_le_mul_right supply_before (Nat.sub_le net_in toll)
  have hminted2 : escrow_before * minted <= net_in * supply_before :=
    Nat.le_trans hminted hpriced
  calc
    escrow_before * (supply_before + minted)
        = escrow_before * supply_before + escrow_before * minted :=
          Nat.mul_add escrow_before supply_before minted
    _ <= escrow_before * supply_before + net_in * supply_before :=
          Nat.add_le_add_left hminted2 (escrow_before * supply_before)
    _ = (escrow_before + net_in) * supply_before :=
          (Nat.add_mul escrow_before net_in supply_before).symm

theorem toro_unwrap_holder_floor
    (escrow_before supply_before net_in toll burnShareBps : Nat)
    (_hescrow : 0 < escrow_before) (_hsupply : 0 < supply_before)
    (htollNet : toll <= net_in) (hnetSupply : net_in <= supply_before)
    (hburnShare : burnShareBps <= 10000) :
    let burn := toll * burnShareBps / 10000
    let redeem := net_in - toll
    let out := redeem * escrow_before / supply_before
    let nextEscrow := escrow_before - out
    let nextSupply := supply_before - (redeem + burn)
    nextEscrow * supply_before >= escrow_before * nextSupply := by
  dsimp
  let burn := toll * burnShareBps / 10000
  let redeem := net_in - toll
  let out := redeem * escrow_before / supply_before
  let retired := redeem + burn
  have hburn_le : burn <= toll :=
    mul_div_10000_le_self toll burnShareBps hburnShare
  have hretired_le : retired <= supply_before := by
    unfold retired
    unfold redeem
    omega
  have hout_le_escrow : out <= escrow_before := by
    unfold out
    apply Nat.div_le_of_le_mul
    have hredeem_le : redeem <= supply_before := by
      unfold redeem
      omega
    exact Nat.mul_le_mul_right escrow_before hredeem_le
  have hout_supply_le : out * supply_before <= escrow_before * retired := by
    have h1 : out * supply_before <= redeem * escrow_before :=
      Nat.div_mul_le_self (redeem * escrow_before) supply_before
    have h2 : redeem * escrow_before <= retired * escrow_before :=
      Nat.mul_le_mul_right escrow_before (by unfold retired; omega)
    have h3 : retired * escrow_before = escrow_before * retired :=
      Nat.mul_comm retired escrow_before
    rw [h3] at h2
    exact Nat.le_trans h1 h2
  calc
    escrow_before * (supply_before - retired)
        = escrow_before * supply_before - escrow_before * retired :=
          Nat.mul_sub_left_distrib escrow_before supply_before retired
    _ <= escrow_before * supply_before - out * supply_before :=
          Nat.sub_le_sub_left hout_supply_le
            (escrow_before * supply_before)
    _ = (escrow_before - out) * supply_before :=
          (Nat.mul_sub_right_distrib escrow_before out supply_before).symm

/-! 2. SlotReferenceFee dual ratchet. -/

def clampNat (lo hi x : Nat) : Nat :=
  Nat.min hi (Nat.max lo x)

def quadraticRatchetBps
    (base cap floor hits free : Nat) : Nat :=
  let n := hits - free
  clampNat base cap (base + floor * (n * n))

theorem quadratic_ratchet_bps_bounded
    (base cap floor hits free : Nat) (hbaseCap : base <= cap) :
    base <= quadraticRatchetBps base cap floor hits free ∧
      quadraticRatchetBps base cap floor hits free <= cap := by
  unfold quadraticRatchetBps clampNat
  dsimp
  have hcap : Nat.min cap
      (Nat.max base (base + floor * ((hits - free) * (hits - free)))) <= cap :=
    Nat.min_le_left cap _
  have hbase : base <= Nat.min cap
      (Nat.max base (base + floor * ((hits - free) * (hits - free)))) :=
    Nat.le_min.mpr
      ⟨hbaseCap, Nat.le_max_left base _⟩
  exact ⟨hbase, hcap⟩

theorem quadratic_ratchet_bps_mono_hits
    (base cap floor hits1 hits2 free : Nat) (hhits : hits1 <= hits2) :
    quadraticRatchetBps base cap floor hits1 free <=
      quadraticRatchetBps base cap floor hits2 free := by
  unfold quadraticRatchetBps clampNat
  dsimp
  have hn : hits1 - free <= hits2 - free :=
    Nat.sub_le_sub_right hhits free
  have hsq : (hits1 - free) * (hits1 - free) <=
      (hits2 - free) * (hits2 - free) :=
    Nat.mul_le_mul hn hn
  have hfl : floor * ((hits1 - free) * (hits1 - free)) <=
      floor * ((hits2 - free) * (hits2 - free)) :=
    Nat.mul_le_mul_left floor hsq
  have hraw : base + floor * ((hits1 - free) * (hits1 - free)) <=
      base + floor * ((hits2 - free) * (hits2 - free)) :=
    Nat.add_le_add_left hfl base
  have hmax : Nat.max base
        (base + floor * ((hits1 - free) * (hits1 - free))) <=
      Nat.max base
        (base + floor * ((hits2 - free) * (hits2 - free))) :=
    Nat.max_le.mpr
      ⟨Nat.le_max_left base _,
       Nat.le_trans hraw (Nat.le_max_right base _)⟩
  have hmin : Nat.min cap
        (Nat.max base (base + floor * ((hits1 - free) * (hits1 - free)))) <=
      Nat.min cap
        (Nat.max base (base + floor * ((hits2 - free) * (hits2 - free)))) :=
    Nat.le_min.mpr
      ⟨Nat.min_le_left cap _,
       Nat.le_trans (Nat.min_le_right cap _) hmax⟩
  exact hmin

def slotReferenceFee (base cap fast slow : Nat) : Nat :=
  clampNat base cap (Nat.max fast slow)

theorem slot_reference_fee_bounded
    (base cap fast slow : Nat) (hbaseCap : base <= cap) :
    base <= slotReferenceFee base cap fast slow ∧
      slotReferenceFee base cap fast slow <= cap := by
  unfold slotReferenceFee clampNat
  have hcap : Nat.min cap (Nat.max base (Nat.max fast slow)) <= cap :=
    Nat.min_le_left cap _
  have hbase : base <= Nat.min cap (Nat.max base (Nat.max fast slow)) :=
    Nat.le_min.mpr
      ⟨hbaseCap, Nat.le_max_left base (Nat.max fast slow)⟩
  exact ⟨hbase, hcap⟩

theorem slot_reference_fee_mono
    (base cap fast1 fast2 slow1 slow2 : Nat)
    (hfast : fast1 <= fast2) (hslow : slow1 <= slow2) :
    slotReferenceFee base cap fast1 slow1 <=
      slotReferenceFee base cap fast2 slow2 := by
  unfold slotReferenceFee clampNat
  have hmaxInner : Nat.max fast1 slow1 <= Nat.max fast2 slow2 :=
    Nat.max_le.mpr
      ⟨Nat.le_trans hfast (Nat.le_max_left fast2 slow2),
       Nat.le_trans hslow (Nat.le_max_right fast2 slow2)⟩
  have hraw : Nat.max base (Nat.max fast1 slow1) <=
      Nat.max base (Nat.max fast2 slow2) :=
    Nat.max_le.mpr
      ⟨Nat.le_max_left base (Nat.max fast2 slow2),
       Nat.le_trans hmaxInner (Nat.le_max_right base (Nat.max fast2 slow2))⟩
  exact Nat.le_min.mpr
    ⟨Nat.min_le_left cap _, Nat.le_trans (Nat.min_le_right cap _) hraw⟩

def fastScheduleBps
    (base cap floor floorHits free actorHits threshold : Nat) : Nat :=
  if actorHits >= threshold then
    quadraticRatchetBps base cap floor floorHits free
  else
    base

theorem slot_reference_bystander_immunity
    (base cap floor floorHits free actorHits threshold : Nat)
    (hbystander : actorHits < threshold) :
    fastScheduleBps base cap floor floorHits free actorHits threshold = base := by
  unfold fastScheduleBps
  have hnot : ¬ actorHits >= threshold := by omega
  simp [hnot]

structure SlotRatchetState where
  lastSlot : Nat
  fastSlotHits : Nat
  slowMilliHits : Nat

def updateGlobalFast (g : SlotRatchetState) (slot : Nat) : SlotRatchetState :=
  if slot > g.lastSlot then
    { g with lastSlot := slot, fastSlotHits := 1 }
  else
    { g with fastSlotHits := g.fastSlotHits + 1 }

def updateActor (a : SlotRatchetState) (slot window : Nat) : SlotRatchetState :=
  if slot > a.lastSlot then
    let dt := slot - a.lastSlot
    let decay := dt * 1000 / Nat.max window 1
    let slow := a.slowMilliHits - decay
    { lastSlot := slot, fastSlotHits := 1, slowMilliHits := slow + 1000 }
  else
    { a with fastSlotHits := a.fastSlotHits + 1,
             slowMilliHits := a.slowMilliHits + 1000 }

def advanceSlotRatchet
    (minReferenceAmount : Nat) (g a : SlotRatchetState)
    (slot window amount : Nat) : SlotRatchetState × SlotRatchetState :=
  if amount < minReferenceAmount then
    (g, a)
  else
    (updateGlobalFast g slot, updateActor a slot window)

theorem slot_reference_dust_immunity
    (minReferenceAmount : Nat) (g a : SlotRatchetState)
    (slot window amount : Nat) (hdust : amount < minReferenceAmount) :
    (advanceSlotRatchet minReferenceAmount g a slot window amount).1 = g ∧
      (advanceSlotRatchet minReferenceAmount g a slot window amount).2 = a := by
  unfold advanceSlotRatchet
  simp [hdust]

theorem slot_reference_up_hit_monotone
    (base cap floor free hits1 hits2 : Nat) (hhits : hits1 <= hits2) :
    quadraticRatchetBps base cap floor hits1 free <=
      quadraticRatchetBps base cap floor hits2 free :=
  quadratic_ratchet_bps_mono_hits base cap floor hits1 hits2 free hhits

def decaySlowHitsAtDt (slowHits window dt : Nat) : Nat :=
  if dt >= window then
    0
  else
    slowHits * (window - dt) / window

theorem slow_decay_monotone_down_time
    (slowHits window dt1 dt2 : Nat)
    (_hwindow : 0 < window) (hdt : dt1 <= dt2) :
    decaySlowHitsAtDt slowHits window dt2 <=
      decaySlowHitsAtDt slowHits window dt1 := by
  unfold decaySlowHitsAtDt
  by_cases h1 : dt1 >= window
  · have h2 : dt2 >= window := by omega
    simp [h1, h2]
  · by_cases h2 : dt2 >= window
    · simp [h1, h2]
    · have hlt1 : dt1 < window := by omega
      have hlt2 : dt2 < window := by omega
      have hwdt : window - dt2 <= window - dt1 :=
        Nat.sub_le_sub_left hdt window
      have hmul : slowHits * (window - dt2) <=
          slowHits * (window - dt1) :=
        Nat.mul_le_mul_left slowHits hwdt
      have hdiv : slowHits * (window - dt2) / window <=
          slowHits * (window - dt1) / window :=
        Nat.div_le_div_right hmul
      simp [h1, h2]
      exact hdiv

theorem slot_reference_down_time_monotone
    (base cap floor free slowHits window dt1 dt2 : Nat)
    (hwindow : 0 < window) (hdt : dt1 <= dt2) :
    quadraticRatchetBps base cap floor
        (decaySlowHitsAtDt slowHits window dt2 / 1000) free <=
      quadraticRatchetBps base cap floor
        (decaySlowHitsAtDt slowHits window dt1 / 1000) free := by
  apply quadratic_ratchet_bps_mono_hits
  exact Nat.div_le_div_right
    (slow_decay_monotone_down_time slowHits window dt1 dt2 hwindow hdt)

theorem slot_reference_slow_reset_at_window
    (slowHits window dt : Nat) (hdt : dt >= window) :
    decaySlowHitsAtDt slowHits window dt = 0 := by
  unfold decaySlowHitsAtDt
  simp [hdt]

/-! 3. Geometric ReferralTree conservation and cycle impossibility. -/

def geoRun : Nat -> Nat -> Nat -> Nat × Nat
  | 0, fee, _ratio => (0, fee)
  | depth + 1, fee, ratio =>
      let earn := fee * ratio / 10000
      if earn = 0 then
        (0, fee)
      else
        let rest := geoRun depth (fee - earn) ratio
        (earn + rest.1, rest.2)

theorem referral_geometric_conservation
    (depth fee ratio : Nat) (hratio : ratio <= 10000) :
    (geoRun depth fee ratio).1 + (geoRun depth fee ratio).2 = fee := by
  induction depth generalizing fee with
  | zero =>
      simp [geoRun]
  | succ depth ih =>
      let earn := fee * ratio / 10000
      by_cases hearn : earn = 0
      · simp [geoRun, earn, hearn]
      · have hearnNe : fee * ratio / 10000 ≠ 0 := by
          intro hzero
          exact hearn (by unfold earn; exact hzero)
        have hle : earn <= fee :=
          mul_div_10000_le_self fee ratio hratio
        have hih := ih (fee - earn)
        have hunfold :
            geoRun (depth + 1) fee ratio =
              (earn + (geoRun depth (fee - earn) ratio).1,
               (geoRun depth (fee - earn) ratio).2) := by
          rw [geoRun.eq_2]
          dsimp
          rw [ite_eq_right hearnNe]
        rw [hunfold]
        dsimp
        omega

theorem monotonic_chain_lt
    (n : Nat) (seq : Nat -> Nat)
    (hstep : forall i, i < n -> seq (i + 1) < seq i)
    (hn : 0 < n) : seq n < seq 0 := by
  induction n with
  | zero =>
      omega
  | succ k ih =>
      cases k with
      | zero =>
          exact hstep 0 (by omega)
      | succ j =>
          have hprefix : forall i, i < j + 1 -> seq (i + 1) < seq i := by
            intro i hi
            exact hstep i (by omega)
          have hlt : seq (j + 1) < seq 0 :=
            ih hprefix (by omega)
          have hlast : seq (j + 2) < seq (j + 1) :=
            hstep (j + 1) (by omega)
          exact Nat.lt_trans hlast hlt

theorem referral_bind_seq_cycle_impossible
    (n : Nat) (seq : Nat -> Nat)
    (hn : 0 < n)
    (hstep : forall i, i < n -> seq (i + 1) < seq i)
    (hcycle : seq n = seq 0) : False := by
  have hlt : seq n < seq 0 :=
    monotonic_chain_lt n seq hstep hn
  omega

/-! 4. Fomo3D 60/30/10 split conservation and no-referrer equivalence. -/

structure FomoSplit where
  pot : Nat
  dividends : Nat
  referral : Nat
  creator : Nat

def fomoSplit (amount : Nat) (hasRef : Bool) : FomoSplit :=
  let pot := amount * 6000 / 10000
  let dividends := amount * 3000 / 10000
  let referral := if hasRef then amount * 500 / 10000 else 0
  let creator := amount - pot - dividends - referral
  { pot := pot, dividends := dividends, referral := referral, creator := creator }

theorem fomo_split_conservation (amount : Nat) (hasRef : Bool) :
    let s := fomoSplit amount hasRef
    s.pot + s.dividends + s.referral + s.creator = amount := by
  cases hasRef with
  | false =>
      unfold fomoSplit
      dsimp
      have hle := floor_sum_three_le amount 6000 3000 0 (by omega)
      simp at hle
      omega
  | true =>
      unfold fomoSplit
      dsimp
      have hle := floor_sum_three_le amount 6000 3000 500 (by omega)
      omega

theorem fomo_noref_equivalence (amount : Nat) :
    (fomoSplit amount true).creator + (fomoSplit amount true).referral =
      (fomoSplit amount false).creator := by
  unfold fomoSplit
  dsimp
  have hle := floor_sum_three_le amount 6000 3000 500 (by omega)
  omega

/-! 5. BlenderVaults master split and 100x.broker 60/30/10 split. -/

structure DeltaNeutralSplit where
  lpBps : Nat
  perpBps : Nat

def deltaNeutralSplit
    (leverageBps baseWeightBps : Nat) : DeltaNeutralSplit :=
  let den := leverageBps + baseWeightBps
  let lp := leverageBps * 10000 / den
  { lpBps := lp, perpBps := 10000 - lp }

theorem blender_master_split_conservation
    (leverageBps baseWeightBps : Nat)
    (hden : 0 < leverageBps + baseWeightBps) :
    (deltaNeutralSplit leverageBps baseWeightBps).lpBps +
      (deltaNeutralSplit leverageBps baseWeightBps).perpBps = 10000 := by
  have hlevLeDen : leverageBps <= leverageBps + baseWeightBps := by omega
  have hmul : leverageBps * 10000 <=
      (leverageBps + baseWeightBps) * 10000 :=
    Nat.mul_le_mul_right 10000 hlevLeDen
  have hlp : leverageBps * 10000 / (leverageBps + baseWeightBps) <= 10000 := by
    rw [Nat.div_le_iff_le_mul hden]
    omega
  unfold deltaNeutralSplit
  dsimp
  omega

structure BrokerSplit where
  mech : Nat
  burn : Nat
  dev : Nat

def broker100xSplit (fee : Nat) : BrokerSplit :=
  let mech := fee * 6000 / 10000
  let burn := fee * 3000 / 10000
  let dev := fee - mech - burn
  { mech := mech, burn := burn, dev := dev }

theorem broker_100x_fee_conservation (fee : Nat) :
    let s := broker100xSplit fee
    s.mech + s.burn + s.dev = fee := by
  unfold broker100xSplit
  dsimp
  have hle := floor_sum_two_le fee 6000 3000 (by omega)
  omega

def broker100xDirectionalSplit (fee : Nat) (isLong : Bool) : BrokerSplit :=
  if isLong then broker100xSplit fee else broker100xSplit fee

theorem broker_100x_directional_fee_conservation
    (fee : Nat) (isLong : Bool) :
    let s := broker100xDirectionalSplit fee isLong
    s.mech + s.burn + s.dev = fee := by
  unfold broker100xDirectionalSplit
  cases isLong <;> simp [broker_100x_fee_conservation]

/-! 6. LST roundtrip non-amplification. -/

theorem lst_roundtrip_non_amplification
    (x s L : Nat) (_hL : 0 < L) (_hs : 0 < s) :
    (x * s / L) * L / s <= x := by
  have h1 : L * (x * s / L) <= x * s :=
    Nat.mul_div_le (x * s) L
  have hq : (x * s / L) * L <= x * s := by
    rw [Nat.mul_comm L (x * s / L)] at h1
    exact h1
  apply Nat.div_le_of_le_mul
  calc
    (x * s / L) * L <= x * s := hq
    _ = s * x := Nat.mul_comm x s

/-! 7. LP-Gobbler / lp-zap fee conservation and outward tick coverage. -/

def zapHopFee (pre post feeBps : Nat) : Nat × Nat :=
  let delta := post - pre
  let fee := delta * feeBps / 10000
  (delta - fee, fee)

theorem gobbler_zap_net_fee_conservation
    (pre post feeBps : Nat)
    (hpre : pre <= post) (hbps : feeBps <= 10000) :
    let r := zapHopFee pre post feeBps
    r.1 + r.2 = post - pre := by
  unfold zapHopFee
  dsimp
  have hfee : (post - pre) * feeBps / 10000 <= post - pre :=
    mul_div_10000_le_self (post - pre) feeBps hbps
  have hvalid : (post - pre) + pre = post :=
    Nat.sub_add_cancel hpre
  clear hvalid
  omega

def alignTicksOutward
    (tickLower tickUpper spacing : Int) : Int × Int :=
  let lo := (tickLower / spacing) * spacing
  let rem := tickUpper % spacing
  let hi := if rem = 0 then tickUpper else tickUpper + (spacing - rem)
  (lo, hi)

theorem gobbler_align_ticks_outward_coverage
    (tickLower tickUpper spacing : Int) (hspacing : 0 < spacing) :
    let r := alignTicksOutward tickLower tickUpper spacing
    r.1 <= tickLower ∧ tickUpper <= r.2 := by
  unfold alignTicksOutward
  dsimp
  have hspacingNe : spacing ≠ 0 := by omega
  have hlo : (tickLower / spacing) * spacing <= tickLower :=
    Int.ediv_mul_le tickLower hspacingNe
  let rem := tickUpper % spacing
  have hremNonneg : 0 <= rem :=
    Int.emod_nonneg tickUpper hspacingNe
  have hremLt : rem < spacing :=
    Int.emod_lt_of_pos tickUpper hspacing
  constructor
  · exact hlo
  · by_cases hremZero : rem = 0
    · simp [rem, hremZero]
    · have hdiffNonneg : 0 <= spacing - rem := by omega
      have hright : tickUpper <= tickUpper + (spacing - rem) :=
        Int.le_add_of_nonneg_right hdiffNonneg
      simp [rem, hremZero]
      exact hright

/-! 8. Gacha-VRF split conservation and ring live-seq bound. -/

structure GachaSplit where
  netOut : Nat
  pot : Nat
  creator : Nat

def gachaSplit (amount potBps creatorBps : Nat) : GachaSplit :=
  let pot := amount * potBps / 10000
  let creator := amount * creatorBps / 10000
  let netOut := amount - pot - creator
  { netOut := netOut, pot := pot, creator := creator }

theorem gacha_fee_split_conservation
    (amount potBps creatorBps : Nat)
    (hsum : potBps + creatorBps <= 10000) :
    let s := gachaSplit amount potBps creatorBps
    s.netOut + s.pot + s.creator = amount := by
  unfold gachaSplit
  dsimp
  have hle := floor_sum_two_le amount potBps creatorBps hsum
  omega

def ringEntryIndex (seq capacity : Nat) : Nat :=
  seq % capacity

theorem gacha_ring_entry_index_bound
    (seq capacity : Nat) (hcapacity : 0 < capacity) :
    ringEntryIndex seq capacity < capacity := by
  unfold ringEntryIndex
  exact Nat.mod_lt seq hcapacity

theorem gacha_ring_live_seq_bound
    (seq nextSeq : Nat)
    (hseq : 0 < seq) (hnext : seq < nextSeq) :
    0 < seq ∧ seq < nextSeq ∧ ringEntryIndex seq 128 < 128 := by
  refine ⟨hseq, hnext, ?_⟩
  exact gacha_ring_entry_index_bound seq 128 (by omega)

/-! 9. SOLs4Rent 99/1 split conservation. -/

structure Sols4RentSplit where
  ownerShare : Nat
  fee : Nat

def sols4RentSplit (amount : Nat) : Sols4RentSplit :=
  let ownerShare := amount * 9900 / 10000
  { ownerShare := ownerShare, fee := amount - ownerShare }

theorem sols4rent_split_conservation (amount : Nat) :
    let s := sols4RentSplit amount
    s.ownerShare + s.fee = amount := by
  unfold sols4RentSplit
  dsimp
  have hle : amount * 9900 / 10000 <= amount :=
    mul_div_10000_le_self amount 9900 (by omega)
  omega

/-! Axiom audits for every main theorem. -/

#print axioms toro_burn_pol_eq_toll
#print axioms toro_wrap_holder_floor
#print axioms toro_unwrap_holder_floor

#print axioms slot_reference_fee_bounded
#print axioms slot_reference_fee_mono
#print axioms slot_reference_bystander_immunity
#print axioms slot_reference_dust_immunity
#print axioms slot_reference_up_hit_monotone
#print axioms slot_reference_down_time_monotone
#print axioms slot_reference_slow_reset_at_window

#print axioms referral_geometric_conservation
#print axioms referral_bind_seq_cycle_impossible

#print axioms fomo_split_conservation
#print axioms fomo_noref_equivalence

#print axioms blender_master_split_conservation
#print axioms broker_100x_fee_conservation
#print axioms broker_100x_directional_fee_conservation

#print axioms lst_roundtrip_non_amplification

#print axioms gobbler_zap_net_fee_conservation
#print axioms gobbler_align_ticks_outward_coverage

#print axioms gacha_fee_split_conservation
#print axioms gacha_ring_entry_index_bound
#print axioms gacha_ring_live_seq_bound

#print axioms sols4rent_split_conservation
