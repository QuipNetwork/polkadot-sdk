# Grego audit, October 2026: Remediation in `polkadot-sdk`

This file records how the Quip fork of `polkadot-sdk` answers each finding in
`polkadot-sdk-applicable.md`. All 4 applicable findings are fixed.

Status: on 2026-12-24, on the project owner's decision and ahead of
Grego's retest, this branch was synced with `audit-october-2026` (Aeon,
CertiK and the babe fixture) and moved to the pqhybridsign release
candidate. The hybrid key code is now pqhybridsign 0.2.0's (CertiK's).
Grego's tests were ported onto it, and Grego's checks are kept where 0.2.0
lacked them; where the library already enforces a check (the VRF
identity-key rule), Grego's SDK-side copy is not kept. "After the merge"
below describes that state.

## Basis

| Item | Value |
|---|---|
| Scans | GregoAI wp-2 (2026-11-11) and wp-3 (2026-11-09) |
| Audited pin | `d511a17` on `audit-october-2026`, tag `v0.3.1` |
| Remediation branch | `grego-audit-October2026-remediation` |
| wp-2 merge | `87c83a3`, which merges !17 at head `507edb5` |
| wp-3 merge | `6bc2115`, which merges !18 at head `744f186` |
| pqhybridsign pin | `0c8eaa81`, QUIP HD v1 (pqhybridsign !44), at the audited head. After the sync: the release candidate `26f3692` (pqhybridsign `audit-october-2026`, version 0.2.0) |
| Later merges on this branch | #31 (`95b9e18`, revive max call size), #32 (`6d7f392`, staking bond hold), #33 (`b27c3af`, revive top-up of an empty account) |
| Sync merge | `a8497f4`: merges `audit-october-2026` at `4cc731e` into `b27c3af`. All 14 conflicts (the quip crypto crates, `Cargo.toml`, `Cargo.lock`, `application-crypto`) resolve to the `audit-october-2026` side. Grego's `classical_key.rs`, `suri.rs`, `quip_hd_tests.rs` and `quip_hd_parity.json` are removed. |
| Follow-ups | `30236fa` pins pqhybridsign `26f3692` and fips204 0.5.2; `1885cd4` moves the QPA-01 ed25519 test to F-02; `9b85030` ports Grego's weak-key, junction and VRF identity tests; `9335d0b` stops the pairs echoing a rejected secret URI |

Both branches start from the Aeon fork head `8fcc7e2`, so their first 5
commits are the same commits as on `aeon-audit-October2026-remediation`.
`quip-validator` pins `6bc2115` on its grego remediation branch. The analysis
compared each finding with the commits between `d511a17` and `6bc2115`.

## Findings

Each commit identifier is a commit on the remediation branch. The commit
messages name the wp-2 findings G-001 to G-003.

| Finding | Commit | Remediation |
|---|---|---|
| W2-001 | `6f372c1`, `db78781`, `507edb5` | Fixed for the related instance in this repository. The `sc-cli` key `insert`, `sign`, and `inspect` commands no longer print a secret URI that they reject. `Suri` has no `Debug` output outside tests. The reported command, `insert-hybrid-key`, is in `quip-validator`.<br><br>After the merge: the hybrid pairs' `from_string_with_seed` maps a secret URI parse error to its kind (`InvalidPhrase`, `InvalidPassword`, `InvalidPath`), never `InvalidFormat`, whose `AddressUriError` holds the whole URI (`9335d0b`). Grego's audited head already did this in `suri.rs`; the sync merge `a8497f4` replaced that file with 0.2.0's pair, so between `a8497f4` and `9335d0b` a rejected phrase or password reached the pairs' error text again (`sc-cli` still hid it). `Suri` and its `Debug` rule went with `suri.rs`. |
| W2-002 | `e2b31c6`, `e33f4b7`, `2f4e708`, `0e02eb0`, `59f4581` | Fixed. H3 and H4 refuse the sr25519 identity as the classical half. H1 and H2 refuse every small-order ed25519 classical half. VRF verification and `pair_make_bytes` parse the public key through the suite, so they apply the same checks. A GRANDPA test shows that a vote under a small-order H2 classical half is invalid.<br><br>After the merge: the library checks are in the pinned pqhybridsign (CertiK QPA-01 and QPA-02; F-02 makes Ed25519 strict RFC 8032), and the hybrid pairs are 0.2.0's, which parse the key through the suite for signature verification and the proof of possession. Grego's `classical_key` is replaced by those checks, and Grego's `weak_key_tests` (all four suites, `Pair::verify`, `RuntimePublic::verify`, proof of possession) pass on this code unchanged. VRF verification (`VrfPublic::vrf_verify`, `HybridVrf::vrf_verify`, `vrf_output`, `make_bytes`, `pair_make_bytes`) hands the key bytes to pqhybridsign, whose sr25519 VRF refuses the identity (QPA-02, pinned in pqhybridsign `tests/sr25519_identity.rs`); Grego's suite pre-parse on the VRF surfaces (`2f4e708`, `0e02eb0`) is not kept. The VRF identity test is a reduced port (`9b85030`): pqhybridsign no longer signs with a zero sr25519 scalar, so the test pins that refusal and the suite's refusal of the key. |
| W2-003 | `a30b5a1`, `8bb0c47`, `3bea924`, `b71254d`, `e7cc9d6`, `4fb7d97`, `e8ddb01` | Fixed as recommended. Hybrid junctions use the HKDF hard junction of `pqhybridsign`, and sr25519 and ed25519 hard derivation is removed from the hybrid pairs. A phrase derives through QUIP HD. Soft junctions stay rejected. App pairs forward `from_string_with_seed` to the inner pair. A golden parity file tests QUIP HD end to end through the hybrid `Pair`.<br><br>After the merge: **Grego's `hybrid_leaf` does not ship.** pqhybridsign 0.2.0 derives the two halves of a phrase key on separate paths: the classical half is the Substrate account of the same secret URI (as `subkey` and polkadot.js derive it), and the post-quantum half is QUIP HD v1 (`mnemonic::pq_seed`) at account 0 and an index taken from the junctions. A raw root seed still derives hard junctions with pqhybridsign's HKDF junction, and soft junctions stay refused; Grego's junction test is ported (`9b85030`). App pairs forward `from_string_with_seed` (both sides had this). The golden parity file is removed: it describes `hybrid_leaf` and a 32-byte-seed secret URI profile, and its generator was deleted from pqhybridsign (`1091d98`); `phrase_tests` check 0.2.0's derivation against sp-core and pqhybridsign. `quip-validator`'s own parity vectors are handled in its sync with this branch.<br><br>Secret URI grammar that differs from Grego's profile: 0.2.0 accepts a non-canonical digit junction such as `//01` (a hashed index) and more than two phrase junctions, because the classical half must be the Substrate account for the same secret URI. It also accepts `0x` and 128 hex digits (the two component seeds, with no junctions), and `0X…` is a phrase, refused with `InvalidPhrase` where Grego's profile gave `InvalidSeed`. |
| W3-004 | `127bfe8`, `67dcd86`, `e1363a9`, `744f186` | Fixed. The `call` and `instantiate` dry runs clamp the caller's weight limit to one block. The eth dry run and `trace_call` refuse a pallet call heavier than one block. A test pins the clamp, and it also pins `Weight::MAX` after twice the block weight.<br><br>Not taken in code: the RPC deployment rules and the upstream report. These are operations work. |

## Consensus note

The pqhybridsign release candidate makes Ed25519 verification strict RFC
8032 (F-02). That is a consensus-rule change for the fork and
`quip-validator`: old and new binaries disagree on signatures that only
ZIP-215 accepts. Deploy it only with a coordinated relaunch, never as a
rolling upgrade.

## Open work before a release

1. Tag a fork release that contains this branch's merge into
   `audit-october-2026`, and replace the git pin in `quip-validator`.
2. Replace the `pqhybridsign` git pin `26f3692` with the published 0.2.0.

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
- **W3-004:** the dry-run clamp of the `call` runtime API moved, together with its code, into stable2612's `runtime_api::dry_run_call`. The `instantiate` clamp stays in the runtime-API macro.
- **W3-004, continued:** the eth dry run (and `trace_call`) refuses a pallet call whose dispatch weight exceeds `evm_max_extrinsic_weight()` (the normal class's `max_extrinsic` scaled by `MaxEthExtrinsicWeight`, not the block). The `call` and `instantiate` clamps use `max_block`. It checks the call that stable2612 decodes once and dispatches (#13947), not a second decode.
- **W3-004, tests:** step A's W3-004 tests pass unchanged at step B. A new test checks the refusal at its exact boundary: the call's whole dispatch weight against the bound.
- **#33 (revive top-up of an empty account, QUI-2810):** its rule is now scoped. It applies to accounts outside revive's frame lifecycle: signed accounts, provider-kept accounts and sufficient-only accounts. Existing contracts, contracts created in the transaction (a termination payout to one still in its constructor included) and precompile accounts keep stable2612's #14151 predicate. At step A the rule never reached contract accounts, because they did not exist yet when their value arrived; stable2612 gives them their provider first.
- **#31 (revive max call size):** the runtime-pallets decode keeps step A's limit for a call without nested calls. It decodes the plain call under the limit and then wraps it as a `CachedCall`; a call holding nested calls also counts their kept copies. The pallet's default `MaxRuntimePalletsCallSize` moved from `u32::MAX` ("no limit") to `DEFAULT_MAX_CALL_SIZE`, because stable2612 bounds that decode site. Runtimes that set their own value, the Quip validator included, are unaffected.
