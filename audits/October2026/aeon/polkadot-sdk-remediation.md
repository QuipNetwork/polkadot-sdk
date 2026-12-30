# Aeon audit, October 2026: Remediation in `polkadot-sdk`

This file records how the Quip fork of `polkadot-sdk` answers each finding in
`polkadot-sdk-applicable.md`. Of the 10 applicable findings, 4 are fixed, 1 is
mitigated, and 5 are acknowledged without a fix. No applicable finding is open.

Two findings changed code in this repository: QUIP-12 and QUIP-31. Three more
are fixed in the `quip-validator` runtime, and the fork stays equal to upstream
for them. The record for that repository is
`audits/October2026/aeon/quip-validator-remediation.md` in `quip-validator`.

## Basis

| Item | Value |
|---|---|
| Report | *Quip Chain security audit*, Aeon, v1.1 final, 2026-11-17 |
| Audited pin | `d511a17` on `audit-october-2026` |
| Remediation base | `d511a17` on `audit-october-2026` |
| Remediation branch | `aeon-audit-October2026-remediation` |
| Remediation merge | `0954653`, which merges !13 at head `8fcc7e2` |
| Aeon fix-review heads | `3e74664` for QUIP-12 and `8fcc7e2` for QUIP-31 |
| Pin in `quip-validator` | `8fcc7e2`, the same commit as the merged head |

The analysis compared each finding with the five commits between `d511a17` and
`8fcc7e2`, and then checked the tree at `0954653` for the changed code. The
analysis did not run the test suite.

## Findings

A commit identifier without a repository name is a commit on the remediation
branch of this repository.

| Finding | Commit | Remediation |
|---|---|---|
| QUIP-01 | none | Fixed in `quip-validator`, commit `6a330ec`. A `TimestampFloor` hook in the runtime rejects a block whose timestamp is earlier than the configured emission start. The hook runs before staking anchors the first era.<br><br>Not taken: the `MinimumEraStart` bound in the `pallet-staking` of this fork. The runtime hook gives the same protection, so the pallet stays equal to upstream. |
| QUIP-05 | none | Acknowledged, with no code change. `substrate/frame/session/src/historical/mod.rs` is equal to upstream. A saved proof that lands after the session ends still fails. The slashing runbook in `quip-validator` records that limitation.<br><br>Not taken: the two patches to the historical session pallet. The first recomputes the root from the queued keys. The second adds a `CurrentSessionKeys` storage value, which needs a storage migration and a weight review. Quip kept the pallet equal to upstream. |
| QUIP-06 | none | Acknowledged, with no code change. `make_payout` is equal to upstream. The fix review records the case as an upstream-equivalent reward exit.<br><br>Not taken: the patch that pays the stash account when the `Payee` record is gone. The loss needs an era to stay unclaimed for the whole unbonding period, and any account can call `payout_stakers` first. This repository does not hold the written reason that Quip gave to Aeon. |
| QUIP-07 | none | Acknowledged, with no code change. `do_payout_stakers` and `kill_stash` are equal to upstream. The disposition is the same as for QUIP-06.<br><br>Not taken: the patch that makes `withdraw_unbonded` fail with `UnclaimedRewards` while a claimable page remains. Any account can claim the pending eras during the unbonding period. |
| QUIP-08 | none | Acknowledged, with no code change. `substrate/frame/vesting/src/lib.rs` is equal to upstream. The README of the mempool pallet in `quip-validator` records the decision.<br><br>Not taken: the self-transfer guard in the vesting pallet. Quip kept the pallet equal to upstream. The attack costs the proposer the full reward. |
| QUIP-09 | none | Fixed in `quip-validator`, commits `5f9b5a0` and `fa7bea4`. `BondingDuration` is 30 eras in both runtimes, so stake that unbonds after the election snapshot stays bonded until the deferred slash applies.<br><br>Not taken: the patch to `consolidate_unlocked` in the staking pallet of this fork, which keeps `BondingDuration` at 28. Quip changed the runtime parameter and kept the pallet equal to upstream. The long-term recommendation, one era counter for unbonding and slashing, is not done. |
| QUIP-11 | none | Fixed for BABE in `quip-validator`, commits `0cb20f8` and `d70229f`. An `ActiveBabeKeyOwner` wrapper in the runtime checks the active BABE index of the key against `Session::Validators`. The fix needs no change in this fork.<br><br>Not taken: the same wrapper for GRANDPA, and the long-term rule that stops a validator from queueing a key that is still active for another validator. That rule would change the session pallet of this fork. |
| QUIP-12 | `3e74664` | Fixed as recommended. `validate` in `pallet-staking` rejects a commission increase while an asynchronous election is active or ready for export, with the new `CommissionChangeDuringElection` error at index 34. An account with no current `Validators` entry can register only at zero commission during a round, which closes re-entry after `chill` or `nominate`. A provider with zero duration is exempt, because it holds no snapshot. `commission_tests.rs` covers the cases.<br><br>Remaining: the extra weight on `validate` is a hand-written allowance of one read, 3,500 proof bytes and 5,000,000 picoseconds. It needs a benchmark run on the reference machine before a release. |
| QUIP-20 | none | Acknowledged, with no code change. `Historical::prove` is equal to upstream. After one `set_keys`, the previous key stays an active authority but has no provable owner. The slashing runbook in `quip-validator` records the limitation.<br><br>Not taken: the patch to `Historical::prove` in the historical session pallet. Quip kept the pallet equal to upstream, as for QUIP-05. |
| QUIP-31 | `8fcc7e2`, `ecf227e`, `b5968b5`, `ed35531` | Mitigated. `randomness_change_epoch` in `pallet-babe` now consumes segments `0..=segment_idx`, so the active VRF segment enters the next randomness. This is the inclusive segment fix. New tests cover epochs with 1, 2, 256 and 257 outputs, and two epochs in a row. The three test commits repair the hybrid BABE mock and the equivocation fixture that the tests need.<br><br>Not done yet: the one-session key commitment delay, which the report requires before the key-grinding window counts as closed. QUI-2352 tracks that change. The 64-slot key cutoff is in the `quip-validator` runtime, not in this fork. |

## Open work before a release

The remediation branch is not a release. The fix review lists these
prerequisites for this repository:

1. Tag or release the fork revision that contains the commission guard and the
   BABE segment fix. Then replace the git revision pin in `quip-validator`.
2. Run the `validate` and `validate_commission_increase` benchmarks on the
   reference machine, and replace the hand-written allowance. QUI-2353 tracks
   the weight calibration.
3. Ship the one-session key commitment delay for QUIP-31. QUI-2352 tracks this
   work.

## Reconciled at step B (polkadot-stable2612)

This branch's fixes were carried onto `audit-october-2026-reconciled` in two merge steps:
- **Step A** merged the network tip v0.4.1 (polkadot-stable2609-1), at `fdb467d`.
- **Step B** merged upstream polkadot-stable2612 (`a0a6e98`), in the merge `b3ecb884e47` and the commits after it.

At step B every path outside the Quip delta was taken from stable2612. Each path the Quip delta touches got stable2612's version plus the Quip changes. Line survival checked every recorded fix in the hand-resolved paths. Each one survived, except where noted here:
- **The sp-io host functions moved.** stable2612 moved sp-io's runtime interfaces from `lib.rs` to `relay_chain.rs`. The three Quip host functions (`crypto_public_keys`, `crypto_generate` and `crypto_sign_with`) moved with them unchanged: same names, same versions, same signatures.
- **Decode memory under `CachedCall`.** stable2612's `CachedCall` (#14309) keeps a copy of a nested call's bytes. Quip's decode counts now include that copy, which is real heap. The revive runtime-pallets decode keeps step A's limit for a call without nested calls; a call that holds nested calls (a batch, a proxy, sudo) also counts each nested call's kept copy, about twice its payload.
- **GRANDPA concluded-round pruning** (`845eb99`, which predates the October audit) is superseded by upstream #14045, which stops persisting concluded rounds.

The step B gate runs and the path-rule proof are in the `audit-evidence/2026-12-25-sdk-reconcile/step-b/` directory of the Quip audit workspace.

This addendum records how the fixes were carried forward. It does not mean the auditors retested the reconciled tree, or reviewed the upstream commits that stable2612 brings in.
