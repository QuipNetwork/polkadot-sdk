# Grego audit, October 2026: Remediation in `polkadot-sdk`

This file records how the Quip fork of `polkadot-sdk` answers each finding in
`polkadot-sdk-applicable.md`. All 4 applicable findings are fixed.

## Basis

| Item | Value |
|---|---|
| Scans | GregoAI wp-2 (2026-11-11) and wp-3 (2026-11-09) |
| Audited pin | `d511a17` on `audit-october-2026`, tag `v0.3.1` |
| Remediation branch | `grego-audit-October2026-remediation` |
| wp-2 merge | `87c83a3`, which merges !17 at head `507edb5` |
| wp-3 merge | `6bc2115`, which merges !18 at head `744f186` |
| pqhybridsign pin | `0c8eaa81`, QUIP HD v1 (pqhybridsign !44) |

Both branches start from the Aeon fork head `8fcc7e2`, so their first 5
commits are the same commits as on `aeon-audit-October2026-remediation`.
`quip-validator` pins `6bc2115` on its grego remediation branch. The analysis
compared each finding with the commits between `d511a17` and `6bc2115`.

## Findings

Each commit identifier is a commit on the remediation branch. The commit
messages name the wp-2 findings G-001 to G-003.

| Finding | Commit | Remediation |
|---|---|---|
| W2-001 | `6f372c1`, `db78781`, `507edb5` | Fixed for the related instance in this repository. The `sc-cli` key `insert`, `sign`, and `inspect` commands no longer print a secret URI that they reject. `Suri` has no `Debug` output outside tests. The reported command, `insert-hybrid-key`, is in `quip-validator`. |
| W2-002 | `e2b31c6`, `e33f4b7`, `2f4e708`, `0e02eb0`, `59f4581` | Fixed. H3 and H4 refuse the sr25519 identity as the classical half. H1 and H2 refuse every small-order ed25519 classical half. VRF verification and `pair_make_bytes` parse the public key through the suite, so they apply the same checks. A GRANDPA test shows that a vote under a small-order H2 classical half is invalid.<br><br>Not in this repository: the same checks in `Sr25519::verify` and `Ed25519::verify` of `pqhybridsign`. The CertiK MRs !26 and !27 in `pqhybridsign` add them. |
| W2-003 | `a30b5a1`, `8bb0c47`, `3bea924`, `b71254d`, `e7cc9d6`, `4fb7d97`, `e8ddb01` | Fixed as recommended. Hybrid junctions use the HKDF hard junction of `pqhybridsign`, and sr25519 and ed25519 hard derivation is removed from the hybrid pairs. A phrase derives through QUIP HD. Soft junctions stay rejected. App pairs forward `from_string_with_seed` to the inner pair. A golden parity file tests QUIP HD end to end through the hybrid `Pair`. |
| W3-004 | `127bfe8`, `67dcd86`, `e1363a9`, `744f186` | Fixed. The `call` and `instantiate` dry runs clamp the caller's weight limit to one block. The eth dry run and `trace_call` refuse a pallet call heavier than one block. A test pins the clamp, and it also pins `Weight::MAX` after twice the block weight.<br><br>Not taken in code: the RPC deployment rules and the upstream report. These are operations work. |

## Open work before a release

1. Tag a fork release that contains `6bc2115`, and replace the git pin in
   `quip-validator`.
2. Replace the `pqhybridsign` git pin `0c8eaa81` with a published release
   that contains QUIP HD.
