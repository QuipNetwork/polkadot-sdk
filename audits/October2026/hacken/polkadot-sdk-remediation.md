# Hacken audit, October 2026: Remediation in `polkadot-sdk`

This file records how the Quip fork of `polkadot-sdk` answers each finding in
`polkadot-sdk-applicable.md`. Of the 20 applicable findings, 15 have fixes in
this repository. Four are fixed only in `quip-validator`, and 1 is open.

Status: on 2026-12-25, on the project owner's decision and ahead of
Hacken's retest, this branch was synced with `audit-october-2026` (Aeon,
CertiK, the babe fixture and Grego). The hybrid key code is now pqhybridsign
0.2.0's (CertiK's). Four Hacken findings fix the same issues as Grego or
CertiK; for each, "After the sync" names the fix that stands. Hacken tests
that 0.2.0 lacked are ported.

## Basis

| Item | Value |
|---|---|
| Report | Hacken work package 2, preliminary report of 2026-11-20 |
| Audited pin | `d511a17` on `audit-october-2026`, tag `v0.3.1` |
| Remediation branch | `hacken-audit-October2026-remediation` |
| Remediation merge | `78b2c47`, which merges !22 at head `f54dfd9` |
| Fix history | GitHub pull requests #13 to #26 into `audit/oct-2026/h-rem` |
| Sync merge | `887f1fd`: merges `audit-october-2026` at `ec03a36` into `731cb60`. The 16 quip crypto conflicts resolve to 0.2.0's code; `mock.rs` keeps Hacken's `seal_payload`; `benchmarking.rs` takes the fixture file; the grandpa mock builds its pair with `from_seed_slice` |
| Follow-ups | `f26a8e3` regenerates the babe and grandpa equivocation fixtures; `d8198f6` makes `make_bytes` verify once and `VrfInput::new` crate-private; `3540955` ports Hacken's tests |
| pqhybridsign pin after the sync | the release candidate `26f3692` (version 0.2.0), from `audit-october-2026` |

`audit/oct-2026/h-rem` starts at `d511a17` and holds only the Hacken fixes.
`quip-validator` pins `f54dfd9` on its Hacken remediation branch. The analysis
compared each finding with the commits between `d511a17` and `f54dfd9`.

## Findings

Each commit identifier is a commit on the remediation branch. The commit
messages name each finding by its Hacken identifier and a remediation number.

| Finding | Commit | Remediation |
|---|---|---|
| F-2026-20490 | none | Fixed in `quip-validator`. The report names `key insert` as the reference behavior, because it already derives the key with the keystore password. `insert-hybrid-key` in `quip-validator` now does the same. |
| F-2026-20525 | `da7ea93ae0`, `03a1b587b0` | Fixed for block seals. A BABE seal signs `quip/babe-seal/v1` followed by the pre-hash, through one helper, `seal_payload`. Seal creation, the three import checks, and `check_equivocation_proof` use it. The change breaks consensus, so it ships with a fresh genesis. On the live testnet only the signer check in `quip-validator` applies.<br><br>Not taken: separate contexts for proofs of possession and for GRANDPA votes, and the leader-election and authority-index checks for an equivocation report. The commits record no reason.<br><br>After the sync: the pallet-babe benchmark reads the equivocation fixture file (`fixtures/equivocation-proof.scale`, from #34) instead of an inline blob, and the fixture is regenerated for the seal domain (`f26a8e3`). |
| F-2026-20777 | `9db31aec4b` | Fixed. `key insert` with a hybrid scheme refuses an empty secret URI and a secret URI with an empty phrase. The forbidden set for mainnet keys is in `quip-validator`. |
| F-2026-0444 | `9db31aec4b` | Fixed. `key insert` with a hybrid scheme refuses an empty or whitespace-only secret URI, and one whose text before the first `///` is empty. `//Alice` and `//Alice///pw` stay accepted. The classical schemes are unchanged. |
| F-2026-20493 | `9f09151e19`, `7f91224c4e` | Fixed. `key insert`, `key sign`, and `key inspect` no longer print a secret URI that they reject. The error names the kind of failure only.<br><br>After the sync (same issue as Grego W2-001): the `sc-cli` commits are the same on both branches. The fork's hybrid pairs also return input-free errors (`9335d0b`, from #29). |
| F-2026-20494 | `1926e4c3ba`, `c170888478`, `06c4d14218`, `4afdec0898`, `74d5652195`, `a30f3f7985`, `f3e8ce7e28` | Fixed as recommended. H1 and H2 refuse every small-order ed25519 half and every non-canonical encoding. H3 and H4 refuse the sr25519 identity. VRF verification and `pair_make_bytes` parse the public key through the suite, so they apply the same checks. A GRANDPA test shows that a vote under a small-order H2 half is invalid.<br><br>After the sync (same issue as Grego W2-002 and CertiK QPA-01/02): CertiK's fix stands. The suites admit keys through pqhybridsign 0.2.0 (QPA-01/02), and its strict RFC 8032 Ed25519 (F-02) refuses every non-canonical encoding, which covers `06c4d14`. The VRF surfaces hand the key to pqhybridsign, whose sr25519 VRF refuses the identity. The G-002 tests stay. |
| F-2026-20495 | `0ca695a802` | Fixed at insertion. `key insert` binds each hybrid scheme to its role: `hybrid-babe-h444` to `babe` and `hybrid-grandpa-h244` to `gran`. It checks the role before it derives a key.<br><br>Not taken: a scheme field in the keystore file, and a re-derivation check before a key is reported as present. The commit moves the detection of a key that is already misfiled to a later startup check, QUI-2555. |
| F-2026-20496 | `433c1a47f2`, `bab4f60873` | Fixed as recommended. Every hybrid hard junction uses the HKDF junction of `pqhybridsign`, and the classical HDKD is removed. A soft junction fails with `SoftKeyInPath`. Keys from junction paths change, and the commit names that change for the release notes. A test shows that the H4 child is not the child of the parent sr25519 scalar alone.<br><br>After the sync (same issue as Grego W2-003): CertiK's split derivation stands. On a raw root seed, every hard junction uses pqhybridsign's HKDF junction, as above. In a phrase secret URI, hard junctions apply to the classical half as in Substrate (sr25519/ed25519 HDKD) and pick the QUIP HD index of the post-quantum half, so "the classical HDKD is removed" no longer holds for phrases. The finding's property does hold: a derived H4 key keeps its FN-DSA half. The H4-child test is ported (`3540955`). |
| F-2026-20520 | `b95ba023f0`, `215dca7b0b` | Fixed for construction and derivation. The suite `from_seed_slice`, `SecretKey::from_bytes`, the pair `from_seed_slice`, `from_master_seed`, and `derive` hold their secret copies in `Zeroizing` buffers.<br><br>Not taken: wiping the buffer that `to_raw_vec` returns at each caller. The commit records this item as not done.<br><br>After the sync (same issue as CertiK QPA-03): CertiK's fix (`cd07e2c`) stands. `from_master_seed` no longer exists in 0.2.0. One residual is recorded for follow-up: `from_component_seeds` builds a plain `[u8; 64]` before moving it into the `ZeroizeOnDrop` pair. |
| F-2026-20536 | `ded998be7f` | Fixed for listing. The listing reads the public key from a hybrid envelope through a struct that has no `suri` field, and lists classical keys from the file name, as upstream does.<br><br>Not taken: a cache of the derived pair. Signing through `key_pair_by_type` still reads the phrase. The commit records both as decisions. |
| F-2026-20545 | none | Fixed in `quip-validator`. The runtime sets `pallet_babe::Config::DisabledValidators` to `Session`. The pallet code that the report names is unchanged. |
| F-2026-20585 | none | Fixed in `quip-validator`, which no longer serves the `babe_epochAuthorship` RPC.<br><br>Not taken: building each key once for the query, and moving the slot walk out of the RPC handler. Removing the RPC removes the cost. |
| F-2026-20514 | none | Open. No commit on the remediation branch changes the `set_keys` weight. |
| F-2026-20517 | `57ca855074` | Fixed. The two grinding tests also require `make_bytes` to return the same bytes for both proofs, under the slot-score context and under `RANDOMNESS_VRF_CONTEXT`. The import test is in `quip-validator`.<br><br>After the sync: the same assertions are in 0.2.0's two grinding tests (`3540955`). |
| F-2026-20518 | `d93888a355` | Fixed in part. `VrfInput::new` is crate-private, so every input goes through `make_vrf_transcript`.<br><br>Not taken: removing `VrfOutput::make_bytes`, because `polkadot-node-primitives` calls it and the removal does not build. Also not taken: refusing the classical scheme in `vrf_sign_with`. The commits record no reason for the second item.<br><br>After the sync: ported onto 0.2.0 (`d8198f6`). |
| F-2026-20519 | `360f727318` | Fixed. H2 and H4 tests sign two messages with the empty nonce, as the pair does, and require different signatures that verify only over their own message.<br><br>After the sync: the same tests, on 0.2.0's H2 and H4 pairs (`3540955`). |
| F-2026-20521 | `340cbd5d79` | Fixed. The tail tests accept a length byte below 255 with a zero tail and refuse a non-zero tail byte. The half tests refuse a valid half that comes with a random other half, in both directions. A cross-suite test shows that a signature from one suite does not verify under the other.<br><br>After the sync: the halves and cross-suite checks are `quip/primitives/crypto-core/tests/half_wise_verification.rs` (`3540955`, `564927a`), on 0.2.0's public API; the cross-suite test walks seeds until keys parse in the other suite. The tail rule is CertiK's `library_interop.rs` `padding_is_canonical`. |
| F-2026-20524 | `0b5bb81d49` | Fixed in part. `make_bytes` verifies a proof once, in `make_bytes_delta`.<br><br>Not taken: removing the separate `vrf_verify` in `check_primary_header`, and an unchecked derivation in `on_finalize`. The commit records both as accepted.<br><br>After the sync: 0.2.0's H4 `make_bytes` verified twice again; it now verifies once (`d8198f6`), with a test that a proof for another input gives no bytes. |
| F-2026-20544 | `dc718a107a` | Fixed. The `pallet-grandpa` mock uses hybrid H2 keys, so its tests build and run. The BABE import test and the randomness test are in `quip-validator`.<br><br>Not taken: porting the `sc-consensus-babe` client tests. The owner chose a node test on the real runtime instead.<br><br>After the sync: the mock builds its pair with `from_seed_slice`, and its equivocation benchmark blob is regenerated (`f26a8e3`). `pallet-grandpa`'s tests pass in release and with `runtime-benchmarks`; at the audited pin they did not compile. |
| F-2026-20586 | none | Addressed in `quip-validator` by a CI gate on the runtime host imports.<br><br>Not taken: moving the three host functions to a separate runtime interface. The commit records this as a decision. |

## Open work before a release

1. Measure the `set_keys` weight with hybrid keys on the reference machine
   (F-2026-20514).
2. Tag a fork release that contains `f54dfd9`, and replace the git pin in
   `quip-validator`.
3. Ship the BABE seal domain only with a fresh genesis.

## Consensus note

This branch carries three consensus-rule changes after the sync. Two come
from pqhybridsign 0.2.0, through the pins of #28 (the framing) and #29 (the
release candidate with F-02); one is Hacken's:
- pqhybridsign 0.2.0 changes the signature framing: the message prefix goes
  from `0x01` (0.1.0) to `0x02`, and the signed message adds a commitment to
  the composite public key, so no H2 or H4 signature (extrinsics, seals,
  votes, proofs of possession) verifies across the two versions;
- the pinned pqhybridsign makes Ed25519 verification strict RFC 8032 (F-02);
- a BABE seal signs `quip/babe-seal/v1` followed by the pre-hash (F-2026-20525).

Old and new binaries reject each other's blocks. Deploy only with a
coordinated relaunch (fresh genesis), never as a rolling upgrade.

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

For this record:
- **F-2026-20586 (host imports):** the host functions behind the validator's host-import gate moved inside sp-io, as described above. Their imported names (`ext_crypto_crypto_*_version_1`) do not change. The gate's upstream list is regenerated for stable2612 when `quip-validator` moves to this line.
