# Hacken audit, October 2026: Findings that apply to `polkadot-sdk`

The source is the Hacken report *Blockchain Protocol Security Analysis Report* for Postquant (`Hacken_Postquant_L1_Quip_WP2_Hybrid_Signature_Integration_Nov2026.pdf` in this folder).
It is the preliminary report of 2026-11-20 for work package 2, the integration of `pqhybridsign` into the Quip chain.
Hacken reviewed the polkadot-sdk fork at `d511a17` and `quip-validator` at `84d4075`.

This file lists the 20 of 32 findings that apply to `polkadot-sdk`.
A finding applies when the report names a file in this repository, or when its fix changes this repository.
For each finding the file gives the classification, the affected files, and the remediation text of the report.
The PDF holds the description and the evidence of each finding. The PDF is the authoritative copy.
Every finding has the status Pending Fix in the preliminary report.

The report lists 32 findings. By severity, 1 is High, 6 are Medium, 16 are Low, and 9 are Info.

## Applicable findings

| ID | Title | Severity | Why it applies to this repository |
|---|---|---|---|
| [F-2026-20490](#f-2026-20490) | Hybrid Key Insertion Ignores Keystore Password And Stalls Finality | Medium | The report names `substrate/client/cli/src/commands/insert_key.rs`. |
| [F-2026-20525](#f-2026-20525) | Browser Signature Can Be Submitted as a False Equivocation | Medium | The report names `quip/primitives/crypto/src/substrate/signature.rs`, `substrate/primitives/consensus/babe`, `substrate/frame/babe`. |
| [F-2026-20777](#f-2026-20777) | Omitted Development Phrase In The Mainnet Key Guard Lets Anyone Control A Validator Seated With It | Medium | The report names `substrate/client/cli/src/commands/insert_key.rs`. |
| [F-2026-0444](#f-2026-0444) | Empty Secret URI Silently Resolves To The Public Development Key And Stops The Validator From Authoring And Voting | Low | The report names `substrate/client/cli/src/commands/insert_key.rs`. |
| [F-2026-20493](#f-2026-20493) | Secret URI Is Disclosed in Error Messages | Low | The report names `substrate/client/cli`. |
| [F-2026-20494](#f-2026-20494) | Weak Classical Public Keys Are Accepted | Low | The report names `quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs`, `quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs`. |
| [F-2026-20495](#f-2026-20495) | Keystore Does Not Bind a Key to Its Scheme | Low | The report names `substrate/client/keystore`. |
| [F-2026-20496](#f-2026-20496) | Hard-Derived Hybrid Keys Reduce to the Classical Scalar | Low | The report names `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`. |
| [F-2026-20520](#f-2026-20520) | Hybrid Key Construction Leaves Secret Copies In Process Memory | Low | The report names `quip/primitives/crypto-core/src/suite/fndsa512.rs`, `quip/primitives/crypto/src/substrate/signature.rs`, `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`, `quip/primitives/crypto/src/substrate/ed25519_fndsa512.rs`. |
| [F-2026-20536](#f-2026-20536) | Keystore Listing Copies Every Secret Into Unwiped Memory | Low | The report names `quip/primitives/crypto/src/substrate/signature.rs`, `substrate/client/keystore/src/local.rs`. |
| [F-2026-20545](#f-2026-20545) | Disabled Validators Keep Producing Blocks | Low | The report names `substrate/frame/babe/src/lib.rs`. |
| [F-2026-20585](#f-2026-20585) | Epoch Authorship Query Re-Derives The Hybrid Key For Every Slot And Occupies Node CPU | Low | The report names `substrate/client/keystore/src/local.rs`, `substrate/client/consensus/babe/src/authorship.rs`, `substrate/client/consensus/babe/rpc/src/lib.rs`. |
| [F-2026-20514](#f-2026-20514) | Session Key Proof Verification Is Under-Weighted | Info | The report names `quip/primitives/crypto/src/substrate/signature.rs`. |
| [F-2026-20517](#f-2026-20517) | Grinding Tests Lock The Pre-Output Hash And Not The Protocol Bytes | Info | The report names `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`, `substrate/client/consensus/babe/src/tests.rs`. |
| [F-2026-20518](#f-2026-20518) | VRF Input Keeps A Transcript The Block Proof Does Not Sign | Info | The report names `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`, `substrate/client/keystore/src/local.rs`, `substrate/primitives/consensus/babe/src/lib.rs`. |
| [F-2026-20519](#f-2026-20519) | Suite Tests Omit The Empty Nonce Passed By Pair Signing | Info | The report names `quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs`, `quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs`, `quip/primitives/crypto/src/substrate/signature.rs`. |
| [F-2026-20521](#f-2026-20521) | Negative Tests for Signature Parsing Are Missing | Info | The report names `quip/primitives/crypto-core/src/suite/fndsa512.rs`, `quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs`, `quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs`, `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`, `quip/primitives/crypto/src/substrate/ed25519_fndsa512.rs`. |
| [F-2026-20524](#f-2026-20524) | Hybrid VRF Proofs Are Verified Redundantly, Including An Unweighted Check In BABE Block Finalization | Info | The report names `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs`, `substrate/frame/babe/src/lib.rs`, `substrate/client/consensus/babe/src/verification.rs`. |
| [F-2026-20544](#f-2026-20544) | Hybrid Consensus Tests Do Not Exercise Hybrid Keys | Info | The report names `substrate/client/consensus/babe`. |
| [F-2026-20586](#f-2026-20586) | Unprefixed Session Key Host Functions Block An Upstream Executor | Info | The report names `quip/primitives/crypto/src/substrate/signature.rs`, `substrate/primitives/io/src/lib.rs`. |

## Findings that do not apply

- F-2026-20487 (BABE Session Key Also Controls the Operator Transaction Account). The report names files in quip-validator only.
- F-2026-20489 (Browser Signer Authorises Transactions from Message Requests). The report names files in quip-validator only.
- F-2026-20513 (Secret URI Parser Keeps A Trailing Newline And Derives A Different Account). The report names files in quip-validator only.
- F-2026-20542 (Testnet Relaunch Reuses Live Consensus Keys, Making Old Signatures Slashable). The report names files in quip-validator only.
- F-2026-20492 (Genesis GRANDPA Keys Are Checked by Length Only, Letting One Unusable Key Halt Finality). The report names files in quip-validator only.
- F-2026-20515 (Browser Envelope Verification Ignores Trailing Bytes). The report names files in quip-validator only.
- F-2026-20516 (Account Export Hashes Bytes That Are Not A Hybrid Key). The report names files in quip-validator only.
- F-2026-20522 (Browser Signer Returns The Master Seed To Page Memory Where Copies Stay Uncleared). The report names files in quip-validator only.
- F-2026-20527 (Hybrid Transactions Make Block Length the Binding Resource, Which Is Underpriced). The report names files in quip-validator only.
- F-2026-20529 (Browser Signer Does Not Check the Genesis Hash of the Payload). The report names files in quip-validator only.
- F-2026-20546 (Revert Command Leaves Block-Production Epoch Data Behind). The report names files in quip-validator only.
- F-2026-20584 (Raw Signing Exports Omit The 256-Byte Hash And The Chain Rejects The Extrinsic). The report names files in quip-validator only.

## Detailed findings

<a id="f-2026-20490"></a>

### F-2026-20490: Hybrid Key Insertion Ignores Keystore Password And Stalls Finality

| Field | Value |
|---|---|
| Severity | Medium |
| Impact rate | 4/5 |
| Likelihood rate | 2/5 |
| Status | Pending Fix |
| Assets | `node/src/insert_hybrid_key.rs` (quip-validator)<br>`substrate/client/cli/src/commands/insert_key.rs` (polkadot-sdk) |

#### Remediation (report text)

Derive the public key with the keystore password before storing it, as key insert does. Reject an insertion when the secret does not re-derive to the public key being stored. Report a key as available only after a signing check succeeds, and report a signing failure as the validator being unable to participate.

<a id="f-2026-20525"></a>

### F-2026-20525: Browser Signature Can Be Submitted as a False Equivocation

| Field | Value |
|---|---|
| Severity | Medium |
| Impact rate | 3/5 |
| Likelihood rate | 2/5 |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`substrate/primitives/consensus/babe` (polkadot-sdk)<br>`substrate/frame/babe` (polkadot-sdk)<br>`crates/transaction-crypto-core/src/lib.rs` (quip-validator)<br>`crates/transaction-crypto-wasm/src/lib.rs` (quip-validator) |

#### Remediation (report text)

Sign block seals under their own context, so a signature made for a message or a transaction cannot seal a header. Sign and verify proofs of possession under their own context, rather than through the ordinary signature path. Give finality votes their own context, separate from block seals, transactions, and proofs of possession. Reject  requests in the browser signer, or wrap them so the bytes signed bytes cannot be a header pre-hash. Show the operator which role a request is asking for. Require an equivocation report to carry a valid leader-election proof for each header, and require the authority index in each header to be the reported key's index. Derive the block-production key and the transaction account from separate secrets, and do not load the block-production key into the browser signer.

<a id="f-2026-20777"></a>

### F-2026-20777: Omitted Development Phrase In The Mainnet Key Guard Lets Anyone Control A Validator Seated With It

| Field | Value |
|---|---|
| Severity | Medium |
| Impact rate | 5/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `node/src/insert_hybrid_key.rs` (quip-validator)<br>`runtime/src/genesis_config_presets.rs` (quip-validator)<br>`substrate/client/cli/src/commands/insert_key.rs` (polkadot-sdk) |

#### Remediation (report text)

Add the development phrase with no derivation path to the forbidden set in  validate_mainnet_network_keys, in the production runtime and in the testnet runtime copy, and add that input to the collision test. Reject an empty secret and a secret with no phrase in insert-hybrid- key, in the hybrid schemes of key insert, and in the genesis derivation tool.

<a id="f-2026-0444"></a>

### F-2026-0444: Empty Secret URI Silently Resolves To The Public Development Key And Stops The Validator From Authoring And Voting

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 3/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `node/src/insert_hybrid_key.rs` (quip-validator)<br>`runtime/src/genesis_config_presets.rs` (quip-validator)<br>`substrate/client/cli/src/commands/insert_key.rs` (polkadot-sdk) |

#### Remediation (report text)

Reject an empty or whitespace-only secret URI, from a file or --suri, and reject a URI whose text before the first /// is empty, in insert- hybrid-key and in the hybrid schemes of key insert. //Alice and //Alice///password stay accepted. In  validate_mainnet_network_keys, also block the BABE key, GRANDPA key and account derived from from_string("").

<a id="f-2026-20493"></a>

### F-2026-20493: Secret URI Is Disclosed in Error Messages

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 3/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `substrate/client/cli` (polkadot-sdk)<br>`node/src/insert_hybrid_key.rs` (quip-validator) |

#### Remediation (report text)

Report a rejected secret by the kind of failure and, where useful, the position of the bad character. Never print the secret itself, in either debug or display form. Keep using the file the insertion command already accepts, and wipe the secret from memory after use. Apply the same limit to the stock key insert path, which prints this error the same way.

<a id="f-2026-20494"></a>

### F-2026-20494: Weak Classical Public Keys Are Accepted

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 1/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs` (polkadot-sdk) |

#### Remediation (report text)

Reject an ed25519 half that has small order, and require its encoding to be canonical. Reject the all-zero sr25519 public key. Run these checks when a public key is decoded and when session keys are registered, so a weak key cannot enter an authority set or an account. Add tests that an identity or small-order classical half is rejected for both suites, including through hybrid verification.

<a id="f-2026-20495"></a>

### F-2026-20495: Keystore Does Not Bind a Key to Its Scheme

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 2/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `substrate/client/keystore` (polkadot-sdk)<br>`node/src/insert_hybrid_key.rs` (quip-validator) |

#### Remediation (report text)

Bind each hybrid scheme to its role at insertion, and reject a role that does not match the scheme. Record the scheme in the keystore file, and return a key only when the recorded scheme matches the one being requested. Report a key as present only after it re-derives under the requested scheme, and use that check for finality lookup and the session-key RPCs.

<a id="f-2026-20496"></a>

### F-2026-20496: Hard-Derived Hybrid Keys Reduce to the Classical Scalar

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 3/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk) |

#### Remediation (report text)

Derive an H4 hard junction from the master seed itself, as the finality suite already derives from its seed, and version the change because it produces different keys. Until that derivation exists, reject hard paths for H4 keys and state that a bare mnemonic is required. Add a test that a child derived from the parent scalar alone is not the H4 child once the derivation includes the master seed.

<a id="f-2026-20520"></a>

### F-2026-20520: Hybrid Key Construction Leaves Secret Copies In Process Memory

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 2/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto-core/src/suite/fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/ed25519_fndsa512.rs` (polkadot-sdk) |

#### Remediation (report text)

In the suite from_seed_slice, clear the expanded-secret array on success and on failure. In  SecretKey::from_bytes, clear the local array after a successful parse. In  Pair::from_seed_slice, from_master_seed, and derive, clear each seed array on success and on failure. Apply the same clearing in the H2 derivation and the H4 derivation. Clear the buffer returned by to_raw_vec at each caller. The pair trait returns an ordinary Vec.

<a id="f-2026-20536"></a>

### F-2026-20536: Keystore Listing Copies Every Secret Into Unwiped Memory

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 2/5 |
| Likelihood rate | 1/5 |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`substrate/client/keystore/src/local.rs` (polkadot-sdk) |

#### Remediation (report text)

When listing keys, read the public key and do not decode the phrase. Wipe the phrase as soon as the pair has been built. Keep the derived pair for the life of the keystore entry. Wipe it when the key is replaced and when the keystore is dropped.

<a id="f-2026-20545"></a>

### F-2026-20545: Disabled Validators Keep Producing Blocks

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 2/5 |
| Likelihood rate | 2/5 |
| Status | Pending Fix |
| Assets | `runtime/src/configs/mod.rs` (quip-validator)<br>`substrate/frame/babe/src/lib.rs` (polkadot-sdk) |

#### Remediation (report text)

Point the block-production pallet's disabled-validator setting at the session pallet, so a disabled author is rejected. Stop a local validator from authoring once it is disabled, so an honest node does not produce a block the runtime will reject. Add a runtime test that reports a validator and then rejects a block that validator authors.

<a id="f-2026-20585"></a>

### F-2026-20585: Epoch Authorship Query Re-Derives The Hybrid Key For Every Slot And Occupies Node CPU

| Field | Value |
|---|---|
| Severity | Low |
| Impact rate | 2/5 |
| Likelihood rate | 2/5 |
| Status | Pending Fix |
| Assets | `substrate/client/keystore/src/local.rs` (polkadot-sdk)<br>`substrate/client/consensus/babe/src/authorship.rs` (polkadot-sdk)<br>`substrate/client/consensus/babe/rpc/src/lib.rs` (polkadot-sdk)<br>`runtime/src/lib.rs` (quip-validator) |

#### Remediation (report text)

In the epoch authorship query, build each local block-production key once and reuse that pair for every slot of the query. Run that slot walk outside the async RPC handler.

<a id="f-2026-20514"></a>

### F-2026-20514: Session Key Proof Verification Is Under-Weighted

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`runtime/src/configs/mod.rs` (quip-validator)<br>`runtime/src/lib.rs` (quip-validator) |

#### Remediation (report text)

Replace pallet_session::weights::SubstrateWeight on the session configuration with a set_keys weight measured on this runtime with hybrid block-production and finality keys.

<a id="f-2026-20517"></a>

### F-2026-20517: Grinding Tests Lock The Pre-Output Hash And Not The Protocol Bytes

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk)<br>`substrate/client/consensus/babe/src/tests.rs` (polkadot-sdk) |

#### Remediation (report text)

In  a_second_valid_proof_has_the_same_vrf_output and grinding_many_valid_proofs_cannot_move_the_output, assert that make_bytes returns the same bytes for both proofs under the slot-score context and under RANDOMNESS_VRF_CONTEXT. Add a block-production import test that builds a hybrid authority with the on-disk keystore and rejects a primary seal after its post-quantum binding changes.

<a id="f-2026-20518"></a>

### F-2026-20518: VRF Input Keeps A Transcript The Block Proof Does Not Sign

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk)<br>`substrate/client/keystore/src/local.rs` (polkadot-sdk)<br>`substrate/primitives/consensus/babe/src/lib.rs` (polkadot-sdk) |

#### Remediation (report text)

Make VrfInput::new private. Build every input through make_vrf_transcript, which writes both halves from one slot. In  vrf_sign_with, reject the classical scheme and sign only with the H4 scheme. Remove the make_bytes method on VrfOutput. Keep the module-level make_bytes that block production calls.

<a id="f-2026-20519"></a>

### F-2026-20519: Suite Tests Omit The Empty Nonce Passed By Pair Signing

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`crates/transaction-crypto-core/src/lib.rs` (quip-validator) |

#### Remediation (report text)

Add an H2 test and an H4 test that sign two different messages with the empty nonce passed by the pair sign method and by the transaction signer, and require the signatures to differ.

<a id="f-2026-20521"></a>

### F-2026-20521: Negative Tests for Signature Parsing Are Missing

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto-core/src/suite/fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto-core/src/suite/ed25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto-core/src/suite/sr25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk)<br>`quip/primitives/crypto/src/substrate/ed25519_fndsa512.rs` (polkadot-sdk) |

#### Remediation (report text)

Add an H2 test and an H4 test that accept a signature whose length byte is below 255 and whose tail is zero, and that reject a signature with a non-zero byte after the encoded length. Cover from_bytes in the shared adapter. Add an H2 test and an H4 test that reject, through the pair verifier, a valid classical half paired with a random post-quantum half, and the reverse. Add a test that rejects an H2 key and signature under the H4 verifier, and the reverse.

<a id="f-2026-20524"></a>

### F-2026-20524: Hybrid VRF Proofs Are Verified Redundantly, Including An Unweighted Check In BABE Block Finalization

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/sr25519_fndsa512.rs` (polkadot-sdk)<br>`substrate/frame/babe/src/lib.rs` (polkadot-sdk)<br>`substrate/client/consensus/babe/src/verification.rs` (polkadot-sdk) |

#### Remediation (report text)

Check each proof once in the node: in the make_bytes helper, drop the explicit  verify_delta call and return make_bytes_delta directly, and drop the separate vrf_verify in check_primary_header, since make_vrf_bytes then rejects a failed proof with the same error. In  on_finalize , derive the bytes without a check, as upstream does: call vrf_make_bytes of the sr25519 component on the pre-output, with the label, binding input and context make_bytes_delta uses, instead of make_vrf_bytes.

<a id="f-2026-20544"></a>

### F-2026-20544: Hybrid Consensus Tests Do Not Exercise Hybrid Keys

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `substrate/client/consensus/babe` (polkadot-sdk) |

#### Remediation (report text)

Port the block-production client tests to a keystore that holds hybrid keys. Reject a seal whose classical half is invalid, a seal whose post- quantum half is invalid, and a verifiable-random-function proof for the wrong slot. Make the finality test helper accept a 929-byte authority id, and run the finality pallet tests in continuous integration. Add a test that the randomness deposited at the end of a block is the bytes derived from the verified hybrid proof.

<a id="f-2026-20586"></a>

### F-2026-20586: Unprefixed Session Key Host Functions Block An Upstream Executor

| Field | Value |
|---|---|
| Severity | Info |
| Impact rate |  |
| Likelihood rate |  |
| Status | Pending Fix |
| Assets | `quip/primitives/crypto/src/substrate/signature.rs` (polkadot-sdk)<br>`substrate/primitives/io/src/lib.rs` (polkadot-sdk)<br>`runtime/src/apis.rs` (quip-validator) |

#### Remediation (report text)

Document ext_crypto_crypto_generate_version_1 and ext_crypto_crypto_sign_with_version_1 as required executor imports. Leave missing host functions forbidden. Move the three host functions onto a separate runtime interface and register that interface on the node. Instantiate this runtime in CI with an executor limited to the upstream host-function set. Fail the job when instantiation fails.
