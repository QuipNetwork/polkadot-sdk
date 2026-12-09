# Aeon audit, October 2026: Findings that apply to `polkadot-sdk`

Source: *Quip Chain security audit*, Aeon, version v1.1 final, dated 2026-11-17
(`quip-chain-audit-v1.1-final.pdf` in this folder).

This file reproduces section 6 of the report for the 10 of 31 findings
that apply to `polkadot-sdk`. The text is converted from the PDF and keeps the wording of the
report. The PDF is the authoritative copy. Severities describe the audited pins. Statuses
are the results of the fix review of 2026-11-17.

## Applicable findings

| ID | Title | Severity | Status | Why it applies to this repository |
|---|---|---|---|---|
| [QUIP-01](#quip-01) | Low-slot genesis timestamp makes emission and staking mint decades of rewards | Medium | FIXED (fix review, Appendix E) | The staking half of the suggested patch adds a `MinimumEraStart` bound to `pallet-staking` in this fork. |
| [QUIP-05](#quip-05) | Copied historical root rejects a saved proof after the session ends | Low | ACKNOWLEDGED (fix review, Appendix E) | Target is `substrate/frame/session/src/historical/mod.rs` in this fork, which is equal to upstream. Both suggested patches change that file. |
| [QUIP-06](#quip-06) | Nominator exit consumes its unpaid reward page | Low | ACKNOWLEDGED (fix review, Appendix E) | Target is `make_payout` in `substrate/frame/staking/src/pallet/impls.rs` in this fork, which is equal to upstream. The suggested patch changes that file. |
| [QUIP-07](#quip-07) | Validator exit blocks its nominators' era payout | Low | ACKNOWLEDGED (fix review, Appendix E) | Targets are `do_payout_stakers` and `kill_stash` in `substrate/frame/staking/src/pallet/impls.rs` in this fork, which are equal to upstream. The suggested patch changes the staking pallet. |
| [QUIP-08](#quip-08) | Self-vesting freeze blocks the solver's payout | Low | ACKNOWLEDGED (fix review, Appendix E) | The suggested patch adds a self-transfer guard to `substrate/frame/vesting/src/lib.rs` in this fork. |
| [QUIP-09](#quip-09) | Stake unbonded after the election snapshot escapes its deferred slash | Low | FIXED (fix review, Appendix E) | Upstream `pallet-staking` behavior, unchanged in this fork. The suggested patch changes `consolidate_unlocked` in the staking pallet. |
| [QUIP-11](#quip-11) | Released BABE key binds an equivocation to the wrong owner | Low | FIXED (BABE case); GRANDPA analogue acknowledged (fix review, Appendix E) | Upstream behavior of the historical session proof in this fork. The recommended fix is in the `quip-validator` runtime. |
| [QUIP-12](#quip-12) | Commission raised after the voter snapshot takes the nominator share | Medium | FIXED (fix review, Appendix E) | Upstream `pallet-staking` behavior. The suggested patch changes `substrate/frame/staking/src/pallet/mod.rs` in this fork, and the fix is in this repository. |
| [QUIP-20](#quip-20) | Active key unprovable after one set_keys | Low | ACKNOWLEDGED (fix review, Appendix E) | Upstream behavior of `Historical::prove` in this fork. The suggested patch changes `substrate/frame/session/src/historical/mod.rs`. |
| [QUIP-31](#quip-31) | Omitted BABE VRF segment lets an incumbent grind its future key | Medium | MITIGATED; probabilistic tail remains (QUI-2352) (fix review, Appendix E) | Target includes the BABE and session pallets in this fork. The inclusive segment fix is in this repository. |

## Findings that do not apply

- QUIP-02: Register-type verifier never finishes on a reachable all-Any join.
- QUIP-03: Status change between the target and voter snapshots breaks the desired count.
- QUIP-04: Keyless election winner poisons the historical validator count.
- QUIP-10: Fully slashed approved validator stalls the election.
- QUIP-13: Miner-registry v1 to v2 migration strands deposits.
- QUIP-14: Mempool v1 migration strands job reward reserves.
- QUIP-15: open_order_ids decodes every order before applying its limit.
- QUIP-16: Dead-code DROP makes the verifier reject a valid program.
- QUIP-17: Negative depth cycle makes verification cost far more than its weight.
- QUIP-18: quantum-pow v0/v1 storage wipe strands miner deposits.
- QUIP-19: SCLR erases a recorded stack underflow.
- QUIP-21: Epoch-boundary equivocation proof is built for the wrong session.
- QUIP-22: Reported equivocator keeps BABE authorship.
- QUIP-23: Token wiring skips explicit security pins when defaults match.
- QUIP-24: Peer is set before the receive security config.
- QUIP-25: renounceOwnership leaves an irrevocable endpoint delegate.
- QUIP-26: Reaped winner with a share below the existential deposit reverts settlement.
- QUIP-27: Over-cap expiry bucket stalls settlement for every user.
- QUIP-28: Open order has no per-solver cap and never prunes its solutions.
- QUIP-29: Solver registration takes no deposit.
- QUIP-30: Closed orders and their submissions are never pruned.

## Detailed findings

<a id="quip-01"></a>

### QUIP-01: Low-slot genesis timestamp makes emission and staking mint decades of rewards

| Field | Value |
|---|---|
| Severity | Medium |
| Status | FIXED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | WP3-Q10a |
| Target | quip-validator at 28e2436, pallets/emission-controller/src/lib.rs, Pallet::accrue quip-validator at 28e2436, runtime/src/configs/staking_rewards.rs, FixedStakingPayout::era_payout |

**Description.** Two reward paths take their start time from the first block timestamp they see, and both accept an ancient one. The pinned presets, including quip-mainnet, enable emission with start_at: None. The storage comment on StartAt states the intent: "None means anchor at the first nonzero on-chain timestamp, never Unix epoch". The code only rejects a timestamp of exactly 0, so a block 1 authored at slot 1 with a timestamp of 6000 ms (6 seconds after the Unix epoch) becomes the anchor.

- Emission controller (pallets/emission-controller/src/lib.rs, Pallet::accrue). The controller anchors its start to that 6-second timestamp. When the next block reports real wall-clock time, accrue funds the full entitlement for the gap between 1970 and today in a single block. The genesis routes then split that funding between the Ising and QVRF destinations.
- Staking rewards (runtime/src/configs/staking_rewards.rs, FixedStakingPayout::era_payout). Staking on_finalize anchors ActiveEra.start to the same early timestamp. At era end, era_payout sizes the reward from the time elapsed since that anchor, so the first era pays for a span of decades. payout_stakers then mints it.

Both come from one root cause: no lower bound on the launch time.

**Severity rationale.** Medium. The impact is minting and payout beyond the schedule (Appendix A): in the tests, the emission path funded more than a full year of entitlement in one block, and the first staking era paid 559,066,461,821,410,451,547 base units, about 559 million QUIP (559,066,461 QUIP), against under 100,000 QUIP for a normal era. At the same rate the controller funds about 56 years of emission, about 1.68 billion QUIP, into the Ising and QVRF pots. The test builds block 1 by hand at slot 1 with a 6000 ms timestamp. An honest node takes the block timestamp from its own clock, and the control test in the same file shows that a launch at wall-clock time mints the normal amount. A real chain reaches the bad state only at block 1 of a new chain, and only if one genesis validator authors that block at a low slot (any low slot works, not only slot 1): either a stock node with its system clock set back, which needs no code change, or a validator doing it on purpose. Reading the source, other nodes import such a block, because the BABE client and the timestamp inherent reject only future slots and times; we have not run this on a multi-node network. Because genesis validators are Foundation-selected operators and the window is a single, visible launch block, we lowered it one step. The quip-mainnet preset uses the same emission settings (Appendix B, note 1), and the guard costs one line.

**Exploit scenario.** The chain starts from the pinned genesis with emission enabled and no explicit start. The first block author, through a clock set back or on purpose, seals block 1 at a low slot with a matching early timestamp (slot 1 and 6000 ms in the test). The test builds this block by hand through Executive::initialize_block, without a seal or the client import path. Block 2 carries real time, but accrue anchors to the previous 6-second timestamp. Block 3 funds every year since 1970 in one go. On the staking side, the test rotates through era 0 at real time and calls payout_stakers, which mints about 559 million QUIP. A control launch anchored at wall-clock time mints under 100,000 QUIP.

**Reproduction.** Two tests, one per path (part-a = emission, part-b = staking):

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_low_slot_genesis_backfill_through_executive -- --nocapture
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_low_slot_era_start_backfills_staking -- --nocapture
```

**Expected:** each fails on the untouched code at the pin, exiting 101 and printing VV-BUG-REPRODUCED. Each passes once the matching fix.patch is applied. Files: handover/QUIP-01/part-a/, handover/QUIP-01/part-b/.

**Recommendation.**

- Short term: refuse any start anchor earlier than a configured earliest launch time. In accrue, return without anchoring while the start is unset and the observed time is below the bound (1700000000 s in the patch). With this guard the emission pallet suite passes 16/16. In staking, add a MinimumEraStart bound so that on_finalize sets ActiveEra.start only at or above it ( 1700000000000 ms in the patch). Note that the staking half of the patch touches the polkadot-sdk fork's pallet-staking.
- Long term: set an explicit emission start in each launch preset instead of anchoring to the first observed block.

<a id="quip-05"></a>

### QUIP-05: Copied historical root rejects a saved proof after the session ends

| Field | Value |
|---|---|
| Severity | Low |
| Status | ACKNOWLEDGED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | - |
| Target | polkadot-sdk at d511a17, substrate/frame/session/src/historical/mod.rs, NoteHistoricalRoot::do_new_session / Historical::prove (unchanged upstream) quip-validator at 28e2436, runtime/src/configs/election.rs (wiring only) |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** When a session begins without a planned key change, the historical pallet copies the previous session's root forward instead of recording the keys that are actually active. The copy is in unchanged upstream pallet-session (historical/mod.rs, NoteHistoricalRoot::do_new_session); runtime/src/configs/election.rs only wires it in the standard way. After exactly one signed Session::set_keys, a newly activated key becomes a BABE and GRANDPA authority in that session, but the copied root still describes the earlier keys and does not contain the new key. A BABE or GRANDPA equivocation proof for the new key validates while the session is live, but once that session ends the same proof is checked against the copied root and rejected with InvalidKeyOwnershipProof. The root is carried forward for every later session until staking plans the next era, so the gap lasts up to the rest of the era. Reports filed during the session, which is what the stock client does when it detects an equivocation, still succeed.

A second test (part-b) covers the rotated-key case. A validator equivocates, then rotates its keys with Session::set_keys. A proof for the old key then fails check_proof with InvalidKeyOwnershipProof for session 8, for two reasons: the current-session trie is rebuilt from NextKeys, where the rotated-away key is absent (the same gap as QUIP-20), and after the next session the stored root for that session was copied from a predecessor that never held the key. Equivocations reported before the rotation, or for sessions whose root was built at era planning, still slash.

**Severity rationale.** Low. After a validator rotates keys mid-era, the historical root for the sessions where the new key is active is copied from a predecessor that never had that key, and after a rotation the old key has no provable owner in the current-session trie. In-session reports through the stock client still work, but a BABE or GRANDPA report that lands after the session ends is rejected, for up to the rest of the era. Both tests save proofs and check them again later, which a real reporter does only when its report lands late. The impact is a narrow slashing-evasion window in unchanged upstream pallet-session code, a concrete but small defense-in-depth gap.

**Exploit scenario.** The proof-of-concept test activates a new consensus key with one signed Session::set_keys, then advances to the first session where that key is a BABE authority and whose historical root was copied from the predecessor. It builds BABE and GRANDPA equivocation evidence by hand, signed with the new key (a real equivocating validator can produce the same), and Historical::prove returns proofs that check_proof accepts while the session is current. The test saves these proofs and checks them again after one session rotation; both then fail check_proof with InvalidKeyOwnershipProof on both direct report paths, so the offence is never recorded. In part-b, the test signs hand-built equivocation headers with //Charlie, generates the ownership proof before a second set_keys and reuses it afterwards; check_proof returns InvalidKeyOwnershipProof for session 8 and no offence is queued. The stock BABE client builds the proof at report time and never saves one, so this path matters only for late reports and for reports made while the old key is still active after the rotation.

**Reproduction.** Two tests (part-a = copied root, part-b = rotated key):

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_copied_root_rejects_saved_equivocation_proof -- --nocapture
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_rotated_key_equivocation_proof -- --nocapture
```

**Expected:** each fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Each passes with its fix.patch. Files: handover/QUIP-05/part-a/, handover/QUIP-05/part-b/.

**Recommendation.**

- Short term: The patch makes NoteHistoricalRoot recompute and store the historical root from the keys actually becoming active (the queued keys) at session start whenever the queued set changed, rather than copying the predecessor root. A proof for the active key then still validates after the session ends.
- Short term (part-b): the patch records the keys actually active in the current session in a new CurrentSessionKeys storage value in the historical pallet and rebuilds the proving trie from those keys rather than from NextKeys, so a saved proof still validates after a rotation. Before production, add the storage migration and weight review that this patch leaves open.
- Note: both suggested patches change the polkadot-sdk fork (substrate/frame/session/src/historical/mod.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-06"></a>

### QUIP-06: Nominator exit consumes its unpaid reward page

| Field | Value |
|---|---|
| Severity | Low |
| Status | ACKNOWLEDGED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | - |
| Target | quip-validator at 28e2436, runtime/src/configs/validator_onboarding.rs, HistoryDepth /BondingDuration (values) polkadot-sdk at d511a17, substrate/frame/staking/src/pallet/impls.rs, make_payout (unchanged upstream) |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** Staking keeps per-era reward data for HistoryDepth (84 eras, set in runtime/src/configs/validator_onboarding.rs), which outlasts the bonding duration (28 eras). These are Polkadot's own values, and the payout code is unchanged upstream pallet-staking. A nominator who earned a share in a past era can therefore exit completely before that era's reward page is ever claimed. Once the nominator chills, unbonds, and calls withdraw_unbonded after the bonding delay, the staking logic reaps the stash and removes its Payee record. When the retained reward page is finally paid out, the payout path looks up the now-missing Payee, finds nothing, and consumes the page while paying the former nominator zero. Rewards are minted only at payout time, so nothing is stranded in storage; the share is simply never minted. The loss needs the era to stay unclaimed for the whole 28-era unbonding period before the nominator withdraws, and payout_stakers is permissionless, so any account can claim it first.

**Severity rationale.** Low. The behavior is unchanged upstream pallet-staking code with Polkadot's own retention values ( HistoryDepth 84, BondingDuration 28), and it only costs a nominator who leaves an era unclaimed for the whole 28-era unbonding period and then withdraws. Anyone can call payout_stakers during that period, so the loss is avoidable, and no funds are stranded because unpaid rewards are simply never minted.

**Exploit scenario.** The proof-of-concept test bonds a nominator with 1,000 UNIT, nominates a live validator, and advances until the nominator sits in the live era exposure for era 1. It gives the validator era points with a direct Staking::reward_by_ids call (authorship does this on a real chain) so the era carries a positive reward budget, then advances past the era. The nominator chills, unbonds its entire stake, and after advancing to era 31 calls withdraw_unbonded, which reaps the stash and clears its Payee. The era 1 reward record is still present, but calling payout_stakers for that page leaves the former nominator's balance unchanged: the page is marked claimed while paying zero. This shows that an exit consumes the share when nobody claims the era during the 28-era unbonding period.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_nominator_exit_consumes_unpaid_share -- --nocapture
```

**Expected:** fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Passes once fix.patch is applied. Files: handover/QUIP-06/.

**Recommendation.**

- Short term: Do not consume a retained reward page unpaid when the destination lookup fails. The patch changes the staking payout path so that when the Payee record is gone after the stash was reaped, make_payout falls back to paying the stash account directly rather than silently dropping the owed share. This preserves the earned reward for a nominator who exited before claiming, keeping the retained page meaningful for the full HistoryDepth.
- Note: the suggested patch changes the polkadot-sdk fork (substrate/frame/staking/src/pallet/impls.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-07"></a>

### QUIP-07: Validator exit blocks its nominators' era payout

| Field | Value |
|---|---|
| Severity | Low |
| Status | ACKNOWLEDGED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | - |
| Target | quip-validator at 28e2436, runtime/src/configs/validator_onboarding.rs, HistoryDepth /BondingDuration (values) polkadot-sdk at d511a17, substrate/frame/staking/src/pallet/impls.rs, do_payout_stakers /kill_stash (unchanged upstream) |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** Staking keeps per-era reward data for HistoryDepth (84 eras, set in runtime/src/configs/validator_onboarding.rs), longer than the bonding duration (28 eras), but the exit path in unchanged upstream pallet-staking does not check for unpaid eras. When a validator chills, unbonds, and calls withdraw_unbonded after the bonding delay, the staking logic reaps the validator stash and deletes its ledger even though earlier eras still hold unpaid reward pages that belong to that validator. Once the ledger is gone, the nominators who backed that validator can no longer claim those retained pages: their payout_stakers call fails with NotStash. The exit needs a public unbond followed by 28 eras of waiting, and any account can claim the pending eras during that time, so the loss only hits eras left unclaimed for that whole period. If the same stash bonds again within HistoryDepth, payout should work again, because claim state and exposure are keyed by era and validator (read from source, not tested). The damage falls on the nominators, not the exiting validator.

**Severity rationale.** Low. It is unchanged upstream pallet-staking behavior with Polkadot's parameters: once an exited validator's ledger is removed, payout_stakers for its older eras fails with NotStash. The validator must unbond publicly and wait 28 eras, and any account can claim the pending eras during that time, so the loss only hits nominators whose rewards were left unclaimed for the whole period.

**Exploit scenario.** The proof-of-concept test bonds a nominator with 1,000 UNIT behind a live validator and advances until the nominator is in the live era exposure for era 1. It gives era points with a direct Staking::reward_by_ids call so era 1 carries a positive budget, then advances past the era. The validator then chills, unbonds its full stake, and after advancing to era 31 calls withdraw_unbonded, which succeeds and reaps the validator stash. With the era 1 reward page still present in storage, the nominator's payout_stakers call for that page now fails because the validator ledger is gone. The test confirms the validator exit completed while the nominator payout remained open, showing that any era nobody claimed during the unbonding period becomes unclaimable for the validator's backers.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_validator_exit_blocks_nominator_payout -- --nocapture
```

**Expected:** fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Passes once fix.patch is applied. Files: handover/QUIP-07/.

**Recommendation.**

- Short term: Require retained reward pages to be settled before the stash is reaped. The patch guards the staking withdraw_unbonded kill path so that, before kill_stash, it scans the eras still held within HistoryDepth and returns a new UnclaimedRewards error if any claimable page for that validator remains. The patch also raises the call's declared weight to account for the extra reads across HistoryDepth, so an exiting validator must first let its nominators' retained pages be paid out.
- Note: the suggested patch changes the polkadot-sdk fork (substrate/frame/staking/src/pallet/impls.rs, substrate/frame/staking/src/pallet/mod.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-08"></a>

### QUIP-08: Self-vesting freeze blocks the solver's payout

| Field | Value |
|---|---|
| Severity | Low |
| Status | ACKNOWLEDGED (fix review, Appendix E) |
| Work package | WP1 |
| Scope questions | - |
| Target | quip-validator at 28e2436, pallets/quantum-compute-mempool/src/lib.rs, Pallet::claim_reward |

**Description.** QUIP-08 is a settlement-escrow release failure in the quantum compute mempool. When a job is proposed, its reward is reserved on the proposer's account; at settlement, Pallet::claim_reward in pallets/quantum-compute-mempool/src/lib.rs unreserves that escrow and then transfers it to the winning solver. The problem is that a signed proposer can create a vesting freeze over their own balance without moving any funds, by self-targeting a vested transfer. Once that freeze is in place, claim_reward unreserves the escrow back into the proposer's free balance, but the follow-on transfer to the solver fails because the balance is Frozen. The failed transfer rolls the whole settlement back, so the escrow stays reserved and the solver is not paid while the lock holds. The proposer picks the vesting schedule: a near start only delays payment, while a far one makes it permanent, since force_remove_vesting_schedule is Root-only. The proposer cannot recover the escrow either, because reclaim_order is closed once a solution exists, so the attack costs the proposer the full reward it denies. Both the vesting and the claim were ordinary signed runtime extrinsics in the reproduction, so no privileged access is needed.

**Severity rationale.** Low. A proposer can create a vesting lock on its own account without moving funds and make claim_reward revert, but it cannot recover the escrow afterwards because reclaim_order is closed once a solution exists, so the attack costs the proposer the full reward it denies. The solver loses its expected payment for off-chain work; no funds move to the attacker.

**Exploit scenario.** In the proof-of-concept test a job spec is registered through Root (on a real chain genesis already inserts the default Ising spec), a solver registers and the proposer proposes a job, reserving the reward on the proposer's account. The solver submits a valid solution, so settlement is ready to pay out. Before settlement, the proposer sends a signed vested transfer that targets the proposer's own account, which creates a vesting freeze over their balance without moving any funds. When Pallet::claim_reward runs, it unreserves the escrow into the proposer's free balance and then tries to transfer it to the solver, but the transfer fails Frozen. The settlement rolls back, the escrow remains reserved, and the solver stays unpaid; the unchanged proof reproduced this and then passed once the production guard was applied.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --test vv_poc_vest_freeze -- --nocapture
```

**Expected:** fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Passes once fix.patch is applied. Files: handover/QUIP-08/.

**Recommendation.**

- Short term: Reject a vested transfer whose source and target are the same account. The patch adds a guard in the vesting pallet's do_vested_transfer that returns InvalidScheduleParams when source == target, on the principle that a vested transfer must move funds before a lock is created. This removes the only step that let a proposer freeze their own balance without moving funds, so the later claim_reward transfer to the solver can no longer be blocked by a self-inflicted freeze. A more local fix in Quip's pallet is to pay the winner straight from the reserve (repatriate_reserved or a hold transfer), which a freeze does not block, instead of unreserving and then transferring.
- Note: the suggested patch changes the polkadot-sdk fork (substrate/frame/vesting/src/lib.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-09"></a>

### QUIP-09: Stake unbonded after the election snapshot escapes its deferred slash

| Field | Value |
|---|---|
| Severity | Low |
| Status | FIXED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | WP3-Q13b |
| Target | quip-validator at 28e2436, runtime/src/configs/validator_onboarding.rs, AdmissionData::electing_voters / election::PlanningSession quip-validator at 28e2436, runtime/src/configs/election.rs, ElectionScheduler::maybe_start |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** Unbonded stake can leave before the deferred slash that should burn it. ElectionScheduler::maybe_start ( runtime/src/configs/election.rs) starts the next-era snapshot at session offset 3. AdmissionData::electing_voters ( runtime/src/configs/validator_onboarding.rs) freezes each validator's and nominator's stake into that era's exposure at that moment. However, upstream pallet-staking, unchanged in the fork, ties an unlock chunk to CurrentEra, while a deferred slash against the frozen exposure applies only when ActiveEra reaches the scheduled era. In the planning window CurrentEra runs one era ahead of ActiveEra. This is a known upstream gap in classic pallet-staking, fixed only in pallet-staking-async by polkadot-sdk #9079 ("Ensure withdrawals don't bypass slashing").

Two variants were proven:

- Validator, planning window (part-a). The validator raises its bond to 3,000 QUIP, then unbonds 1,000 QUIP after the snapshot. The snapshot keeps 3,000 QUIP. The 1,000 QUIP becomes withdrawable before the deferred slash lands, so the slash burns only 2,000 QUIP.
- Nominator, after the snapshot (part-b). The nominator is snapshotted at 3,000 UNIT, then chills and unbonds it all. It withdraws and transfers the full amount before the queued slash applies. This reproduces with a bonding duration of both 28 and 29, so lengthening the bonding window by one era does not fix it.

**Severity rationale.** Low. Stake unbonded between the next-era snapshot and the start of that era can be withdrawn before the deferred slash for that era applies, so part of the exposure escapes an equivocation slash. Only stake unbonded inside that window escapes, only for offences in that one era, and the unbond must come before the offence, so it needs a real equivocation by an admitted validator and an unbond planned before it. This matches a known upstream pallet-staking gap that Parity fixed only in pallet-staking-async (polkadot-sdk #9079). Both tests fail on the untouched code and pass with the fix below, and a control in which the nominator leaves before the snapshot is correctly excluded from the exposure.

**Exploit scenario.** A validator plans to equivocate, or a nominator acts with that foreknowledge: the unbond must come before the offence. After the next-era snapshot is taken, it unbonds. A BABE equivocation report is accepted and queues a deferred slash for era 30. The unlock chunk matures first. withdraw_unbonded releases the stake, it is transferred away, and the slash later burns less than the recorded exposure. The tests rotate sessions with helpers (setting BABE slot and timestamp storage directly in part-b) and build the equivocation from test keys; the timing and constants (BondingDuration 28, SlashDeferDuration 27) are the real ones.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_post_snapshot_unbond_outlives_deferred_slash -- --nocapture
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_era_offset_after_snapshot -- --nocapture
```

**Expected:** each fails on the untouched code at the pin, exiting 101 and printing VV-BUG-REPRODUCED. Each passes with its fix.patch. Files: handover/QUIP-09/part-a/, handover/QUIP-09/part-b/.

**Recommendation.**

- Short term: hold every unlock chunk until the era that could still slash its snapshotted exposure has been processed (part-b/fix.patch). It changes consolidate_unlocked in the staking fork to compute a safe era from ActiveEra, using SlashDeferDuration + 2 - BondingDuration. This covers both variants and keeps BondingDuration at 28, but in practice it lengthens every withdrawal by about one to two eras. The part-a patch, which raises BondingDuration from 28 to 29, closes only the first variant. It is included for reference only, because it changes an approved staking parameter.
- Long term: derive unbonding eligibility and slash application from the same era counter.

<a id="quip-11"></a>

### QUIP-11: Released BABE key binds an equivocation to the wrong owner

| Field | Value |
|---|---|
| Severity | Low |
| Status | FIXED (BABE case); GRANDPA analogue acknowledged (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | WP3-Q13e |
| Target | quip-validator at 28e2436, runtime/src/apis.rs, BabeApi::generate_key_ownership_proof quip-validator at 28e2436, runtime/src/configs/slashing.rs, GuardedReports::report_offence |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** A released BABE key can be bound to the wrong owner. BABE equivocation reports find the offender by checking a key-ownership proof against a session trie that the historical pallet rebuilds from NextKeys. The rebuild is unchanged upstream pallet-session code; Quip's wiring (runtime/src/apis.rs, BabeApi::generate_key_ownership_proof; runtime/src/configs/mod.rs) matches upstream Westend. When a validator rotates away from a BABE key that is still an active authority, a second validator can register that released key as its own queued key. set_keys still requires a proof of possession signed by that key's secret over the second validator's account, so this needs two colluding validators (or two run by one operator). Two problems follow:

- Wrong owner slashed (part-a). Historical::check_proof returns the second validator as owner. A genuine equivocation signed with the released key slashes the second validator, and the real signer goes free.
- One offence, two slashes (part-b). The offences pallet derives the report id from the offence kind, slot and offender account (runtime/src/configs/slashing.rs, GuardedReports::report_offence). Reporting the same signed header pair once against each claimed owner gives two different ids. Both reports pass and both queue a slash, against the two colluding accounts.

**Severity rationale.** Low. A validator that rotates away from a still-active BABE key can hand that key to a second validator, which re-registers it with a proof of possession signed by the same secret key. Reports in that session then bind to the second validator, so two cooperating validators can move a slash onto the one with less at stake, and its nominators bear the loss. The impact would be Medium, but because this needs two Foundation-admitted validators to share a secret key, we lowered it one step. The nearby slashing tests (14 and 15) pass with the fix.

**Exploit scenario.** Validator A equivocates, then rotates to fresh keys. Validator B, cooperating with A, registers A's released BABE key as its own next key while that key is still a BABE authority, using a proof of possession signed with A's BABE secret key (the test builds it with Alice's key over Bob's account). A report signed with the released key now binds to B, so B is slashed and A is not. Reporting the same headers against A as well queues a second slash from the same evidence. The evidence is hand-built, and in part-b the test reports it twice by direct unsigned report calls, once with a proof saved before the rotation; the stock client does not save proofs.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_equivocation_offender_misbind -- --nocapture
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_same_slot_two_offender_slashes -- --nocapture
```

**Expected:** each fails on the untouched code at the pin, exiting 101 and printing VV-BUG-REPRODUCED. Each passes with its fix.patch. Files: handover/QUIP-11/part-a/, handover/QUIP-11/part-b/.

**Recommendation.**

- Short term: replace crate::Historical in the BABE report wiring with an ActiveBabeKeyOwner proof system. For a current-session report, it finds the key's index in Babe::authorities() and requires Session::validators() at that index to match the owner that Historical::check_proof returns. Any report where the two disagree is rejected. Both parts use this fix.
- Long term: stop a validator from queueing a key that is still an active authority for another validator.

<a id="quip-12"></a>

### QUIP-12: Commission raised after the voter snapshot takes the nominator share

| Field | Value |
|---|---|
| Severity | Medium |
| Status | FIXED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | WP3-Q16 |
| Target | quip-validator at 28e2436, runtime/src/configs/election.rs, ElectionScheduler::maybe_start |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** ElectionScheduler::maybe_start in runtime/src/configs/election.rs begins the multi-block election at session offset 3, and at that point AdmissionData snapshots the voters and targets for the next era, including each nominator's stake. The validate call in unchanged upstream pallet-staking, however, updates a validator's commission immediately, and the next era's exposure records that commission when it is planned, with payout_stakers later paying out against the stored value. So a validator can let nominators be snapshotted into its next-era exposure at a low commission, then raise its commission after the snapshot but before the era is planned. The raised commission is the one stored for the era and used at payout, so the nominators whose stake is already locked into the exposure receive a smaller share, or none, while the validator keeps the difference. A nominator cannot escape this by chilling after the snapshot, because its stake stays in the already-queued exposure. In the proof the validator raised commission to 100% after the snapshot and took the nominator's entire reward for that era. No principal is lost, but a validator can repeat this each era by lowering commission before the snapshot and raising it after.

**Severity rationale.** Medium ("economic loss to individual users"). A validator can raise its commission after the voter snapshot locks a nominator into the next era, and the era stores the raised value, so that era's nominator reward goes to the validator. Only rewards are lost, but any approved validator can repeat this each era by lowering commission before the snapshot. The behavior comes from unchanged upstream pallet-staking; Quip's early snapshot at session offset 3 sets the window.

**Exploit scenario.** The proof-of-concept test advances sessions by writing BABE slot and timestamp storage and gives points with note_author; this only handles time and does not change the result. It bonds a nominator with 10,000 UNIT behind a validator running at zero commission and advances until the election round completes, confirming the next-era voter snapshot recorded the nominator's full 10,000 UNIT vote. After the snapshot the nominator chills, but its stake remains in the queued era 2 exposure. The validator then calls validate to raise its commission to 100%, which the pinned code accepts, and when era 2 is planned the stored exposure carries both the nominator's 10,000 UNIT and the 100% commission. On payout for era 2 the nominator receives zero and the validator takes the entire reward point share. A control shows a validator that already runs at 100% commission before the snapshot simply attracts no nominator exposure, which isolates the loss to a commission raise landing after the snapshot.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_commission_raise_after_voter_snapshot -- --nocapture
```

**Expected:** fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Passes once fix.patch is applied. Files: handover/QUIP-12/.

**Recommendation.**

- Short term: Block commission increases while an election holds a voter snapshot. The patch adds a CommissionChangeDuringElection error and changes the staking validate call so that, when a validator raises its commission above its current value, it ensures the election provider's status reports no active election before allowing the change. This stops a validator from raising commission after nominators are snapshotted into its next-era exposure, and the test passed once the guard rejected the post-snapshot increase.
- Note: the suggested patch changes the polkadot-sdk fork (substrate/frame/staking/src/pallet/mod.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-20"></a>

### QUIP-20: Active key unprovable after one set_keys

| Field | Value |
|---|---|
| Severity | Low |
| Status | ACKNOWLEDGED (fix review, Appendix E) |
| Work package | WP3 |
| Scope questions | WP3-Q13d |
| Target | quip-validator at 28e2436, runtime/src/apis.rs, BabeApi::generate_key_ownership_proof |
| Origin | Upstream polkadot-sdk behavior exposed by Quip's configuration |

**Description.** In runtime/src/apis.rs, BabeApi::generate_key_ownership_proof delegates to Historical::prove, which rebuilds the session trie from NextKeys (Session::load_keys, unchanged upstream pallet-session). After a single signed Session::set_keys, a validator's previous BABE key is still an active authority for the rest of the current session and for the whole next session (its queued keys were fixed at the start of the current one), but it is no longer in NextKeys, so the rebuilt trie does not contain it. The GRANDPA runtime API in runtime/src/apis.rs has the same gap. The runtime API still returns an opaque proof for that absent key, yet Historical::check_proof cannot bind it to an owner, so an equivocation by the still-active key cannot be reported. The proof-of-concept test confirmed that the proof worked before the rekey and failed to identify an offender after one Session::set_keys. The rotated-key test under QUIP-05 (part-b) hits this same gap together with the copied root.

**Severity rationale.** Low. After one set_keys, the current-session trie is built from NextKeys, so the old key, which stays an authority for the rest of that session and the next one, has no provable owner. A validator can rotate first and then equivocate in that window without a report the stock client can build. The gap is bounded to about two sessions and sits in unchanged upstream pallet-session code.

**Exploit scenario.** The proof-of-concept test takes a validator whose BABE key is an active authority and performs one signed Session::set_keys to queue new keys. The old key remains in Babe::authorities(), but the runtime API rebuilds the trie from NextKeys and returns a proof for a key that is no longer a trie member. Historical::check_proof then cannot resolve an owner, so an equivocation signed with the still-active key produces no offence. The evidence is hand-built and the runtime API is called in test externalities, which matches the stock client call; the control step reuses a proof saved before the rekey, which real clients do not do.

**Reproduction.**

```sh
SKIP_WASM_BUILD=1 cargo test --manifest-path quip-validator/Cargo.toml --locked -p quip-protocol-runtime --lib vv_poc_active_key_unprovable_after_one_set_keys -- --nocapture
```

**Expected:** fails on the untouched code at the pin, exiting non-zero and printing VV-BUG-REPRODUCED. Passes once fix.patch is applied. Files: handover/QUIP-20/.

**Recommendation.**

- Short term: The proposed patch has Historical::prove reconstruct the trie from the queued keys only when that trie's root matches the stored HistoricalSessions root for the session, and additionally queries the trie so a non-membership result returns None instead of an unusable proof. A proof then succeeds only when it can actually name the active key's owner.
- Note: the suggested patch changes the polkadot-sdk fork (substrate/frame/session/src/historical/mod.rs). A fix in Quip's runtime config may be preferable if you want to keep the fork close to upstream.

<a id="quip-31"></a>

### QUIP-31: Omitted BABE VRF segment lets an incumbent grind its future key

| Field | Value |
|---|---|
| Severity | Medium |
| Status | MITIGATED; probabilistic tail remains (QUI-2352) (fix review, Appendix E) |
| Work package | WP2 |
| Scope questions | WP2-Q14 |
| Target | quip-validator at 28e2436, runtime/src/configs/mod.rs, pallet_session and pallet_babe configuration; polkadot-sdk fork at d511a17, BABE and session pallets |
| Origin | Upstream polkadot-sdk pallet_babe / pallet_session timing, exposed by Quip's EpochDuration configuration. |

**Description.** BABE decides which validator may author in each epoch from per-epoch randomness, and validators rotate their session keys through set_keys. On the audited SDK pin, pallet_babe::randomness_change_epoch mixes (0..segment_idx) and excludes the actively filling VRF segment. With at most 256 primary VRFs in an epoch, none of that epoch's VRFs affect its successor's randomness. That value can be calculated from the prior randomness and epoch index before the key queue closes. An incumbent can generate candidate keys, score them against that predictable value, and install the one that wins the most slots. GRANDPA weight and finality do not change, and no funds are taken directly; this is a fairness and MEV-style bias of block production. The defect is in upstream polkadot-sdk BABE code and is exposed by Quip's epoch length (section 10.1). Our v1.0 explanation that the governing randomness was already published before the key deadline was incorrect.

**Severity rationale.** Medium ("miner/validator can gain an unfair advantage"). The omitted segment was reproduced against upstream SDK source; the key queue timing was shown in the runtime. The modelled edge is small: with two independent candidate keys at n=5 the expected primary eligibility rises by about 0.26 percentage points, a handful of extra authored blocks and a fraction of a QUIP per rekey, net of the rekey fee. It is a repeatable bias available to any incumbent, not a one-off, which is why it is a finding rather than a note. We keep the economic magnitude stated as modelled, since the per-validator net profit depends on the live validator set, key-generation cost and fee competition, which we did not measure end to end.

**Exploit scenario.** Three pieces of evidence establish the key queue and the omitted VRF contribution:

- Deterministic cutoff: on the production local3 runtime (EpochDuration = 2400 slots), a chosen alternative BABE key installed before the j -> j+1 rotation becomes the queued j+2 authority after that rotation. The NextRandomness read before rotation is for j+1, not j+2.
- Live real-VRF capstone: a 4.75-hour run of the real three-node hybrid chain recorded one epoch rotation. After rotation, NextRandomness held a real VRF value (0xbf0eba5c...4264); this observation does not show that j+2 randomness was published before the key cutoff.
- Upstream reproduction: on paritytech/polkadot-sdk master 9c5087e, a test with 100 VRF outputs showed that none entered the mixed randomness, and a 257-output test showed that the last output was dropped. Both fail on the base and pass when the segment range is inclusive. Private evidence: aeonfun/babe-randomness-poc, run 43909328652.

**Reproduction.**

```sh
# Deterministic cutoff (native runtime test)
SKIP_WASM_BUILD=1 cargo test -p quip-protocol-runtime --test b5_cutoff -- --nocapture --test-threads=1
# Live real-VRF capstone (boots the real three-node chain, ~4.75h) python3 -I skills/testnet/run.py --scenario b5-live --duration 17100
```

**Expected:** the cutoff test prints a B5-EVIDENCE JSON line; the live run writes result.json with pass: true, one observed epoch rotation and a real-VRF NextRandomness. Its foreknowledge_lead field was derived from the incorrect epoch interpretation and is not evidence for the finding. Both original runs were green on Blacksmith on the nimrod-quip main branch (live capstone 20261112T022711Z). The upstream reproduction is the causal proof. Original handover files: handover/QUIP-31/. Fix review. SDK PR #12 changes the range to (0..=segment_idx) and mixes the filling segment. The validator fix also rejects session-key changes during the last 64 slots and blocks council BABE config changes. Key selection after the final primary block can still exploit a secondary-only tail. This is a probabilistic mitigation, not elimination. The deterministic one-session key commitment delay is tracked as QUI-2352.

**Recommendation.** Ship the inclusive segment fix, retain the 64-slot cutoff with its stated honest-and-online-share assumptions, and implement the one-session commitment delay before treating the key-grinding window as eliminated.
