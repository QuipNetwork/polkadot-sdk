# CertiK audit, October 2026: Remediation in `polkadot-sdk`

This file records how the Quip fork of `polkadot-sdk` answers the CertiK
findings QPA-01 to QPA-12. The findings concern the `pqhybridsign` library and
the SDK adapters for the four hybrid suites, H1 to H4.

The remediation pins `pqhybridsign` 0.2.0 at `85ba585`, the top of the CertiK
remediation stack in `pqhybridsign`. In 0.2.0, every signature and every VRF
output binds the full hybrid public key. This change replaces the opt-in v2
signatures and VRFs that the original fixes for QPA-05 and QPA-06 added.

## Basis

| Item | Value |
|---|---|
| Remediation base | `a15450c`, the head of `aeon-audit-October2026-remediation` |
| Remediation branch | `certik-audit-October2026-remediation` |
| Remediation merges | `752b2c1`, `9c04ef2`, `2d832ce` and `bc10c67`, which merge `certik/audit/fixes-sdk-port` up to head `8334e32` |
| Original fixes | `audit/certik/01-weak-ed25519-pubkeys` to `audit/certik/12-verifier-msg-length-disagreement` |
| Library pin | `pqhybridsign` `85ba585` (0.2.0) |

The original fix branches sit on top of the `quip-hd` work (G-001 to G-003).
That work is not part of this remediation. The QPA-01 to QPA-04 commits are
cherry-picked onto the Aeon remediation head, so they have new identifiers.
New commits port the other findings to the 0.2.0 API.

## Findings

A commit identifier is a commit on the remediation branch. The original
commit is the fix on the `audit/certik` branch for the finding.

| Finding | Original | Commit | Remediation |
|---|---|---|---|
| QPA-01 | `3dc723b` | `2598810` | Fixed. Tests check that H1 and H2 refuse small-order ed25519 classical keys. |
| QPA-02 | `9e78529` | `58d1b44` | Fixed. Tests check that H3 and H4 refuse the sr25519 identity as the classical key. |
| QPA-03 | `9de17da` | `cd07e2c` | Fixed. Key derivation keeps fewer plain copies of secret seeds. |
| QPA-04 | `fe8f274` | `03387d3` | Fixed by the library pin. `9951465` moves the pin to `85ba585`. |
| QPA-05 | `c2fd204`, `fae6bf7` | `9951465` | Fixed by `pqhybridsign` 0.2.0. Every signature binds the full public key, so the opt-in v2 signatures are not ported. |
| QPA-06 | `d889fd6`, `9bbc219`, `e95d6d6`, `4a2f4c3`, `f84aeaa` | `9951465` | Fixed by `pqhybridsign` 0.2.0. Every VRF output binds the full public key, so BABE needs no VRF version. |
| QPA-07 | `271b553` | `9951465` | Fixed. Hedged signing returns `SigningError` when the library cannot get entropy. |
| QPA-08 | `52b7897` | `9951465` | Fixed by the library pin. |
| QPA-09 | `a8ead80` | `f335480` | Fixed. The hybrid keystore paths call `try_sign` and `try_vrf_sign` and return a signing failure as an error. |
| QPA-10 | `d0fb1af` | `6a26b51` | Fixed by the library pin. A test checks that H2 and H4 refuse a nonzero byte after the declared FN-DSA length. |
| QPA-11 | `a3a99c6` | `9951465` | Fixed by the library pin. |
| QPA-12 | `06e9d5e` | `6a26b51` | Fixed by the library pin. A test signs a 70,000-byte message in the SDK for each suite and verifies it in `pqhybridsign`. |

## Changes from the 0.2.0 port

Commit `9951465` moves the pin and changes key handling in the SDK:

- A hybrid pair stores two component seeds of 32 bytes each, 64 bytes in
  total.
- A recovery phrase gives the same classical key as the Substrate account for
  the same secret URI. The post-quantum key is a QUIP HD leaf. A numeric hard
  junction selects the leaf index. The SDK hashes any other hard junction to
  an index.
- Hard junctions on a raw 32-byte root seed use the library HKDF junction.
  The SDK refuses soft junctions.
- The commit regenerates the H1 to H4 test vectors for the 0.2.0 transcript.

Three later commits finish the port:

- `6f471ae` builds the remaining BABE and GRANDPA test authorities from a
  32-byte root seed, because a hybrid pair no longer takes a 32-byte seed as
  its component seeds.
- `ca0eba5` makes the `app_crypto` pair wrapper forward
  `from_string_with_seed` to the hybrid pair. Before this change, an app key
  such as a GRANDPA key read `//Alice` with the classical path rules and
  failed with `InvalidPath`. A test checks that the app pair and the hybrid
  pair give the same public key for the same secret URI.
- `8334e32` builds the phrase and secret URI path of the hybrid pair without
  `std`. Before this change, a wasm runtime that built a genesis preset from
  `//Alice` used the trait default, which failed with `InvalidPath`. The
  `pqhybridsign` `mnemonic` feature needs `alloc` and not `std`, so every build now
  enables it.

Commit `6181f2d` reformats the quip crypto files and
`substrate/client/keystore/src/local.rs` with the workspace `rustfmt` settings.
It changes no code.

## Verification

- `cargo test -p quip-crypto-primitives-core -p quip-crypto-primitives`
  passes.
- `cargo test -p sp-application-crypto` passes.
- The `quip-validator` node builds against `8334e32`, and
  `build-spec --chain dev` builds the development genesis in the wasm runtime.
- `cargo clippy --all-targets` on the two quip crates, `sc-keystore`, and
  `pallet-babe` gives no warning in the changed code.
- `cargo check --tests` passes on `pallet-babe`, `sp-consensus-babe`,
  `sp-consensus-grandpa`, `sc-cli`, and `sc-keystore`.

## Open work before a release

1. Merge the `quip-validator` CertiK remediation, which pins this fork at
   `8334e32` and ports the genesis presets and signers to the 64-byte seeds.
2. Tag or release `pqhybridsign` 0.2.0, and replace the git revision pin.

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
