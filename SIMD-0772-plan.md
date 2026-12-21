# SIMD-0772 implementation plan

Review basis — [draft PR #772 at 355a461](https://github.com/AshwinSekar/solana-improvement-documents/blob/355a4619131b03f0960883db713b839f103fca63/proposals/0772-post-quantum-consensus-safety.md) and Agave `pq-safety` at `bbe0a4abae`.

**V4 prototype implemented.** Only registration needs to read the
withdrawer from a particular vote-state layout. Keep that check in one helper
and use existing vote-account views everywhere else. Before production
activation, switch the helper and fixtures to [SIMD-0701](https://github.com/solana-foundation/solana-improvement-documents/pull/701)
and reject V4. The PDA, epoch records, signatures and proofs stay unchanged.

**Scope.** Admitted validators sign after voting activation. Verification
and consumption of the additional signal are opt-in. Keep ordinary Alpenglow
votes, certificates, fork choice, roots and RPC commitments independent of PQ
progress. The VAT gate does change the admitted set. A missing proof can stop
PQ reporting indefinitely while ordinary finalization continues.

The draft's safety argument assumes a common trusted start, deterministic
replay, unique block ancestry and secure ML-DSA keys. In each stake record,
less than 20% of admitted weight may violate the signing rule across the
two epochs that use it. This signal provides no liveness guarantee.

## What to review first

- [Registration](programs/vote/src/vote_state/mod.rs) and the [shared instruction](vote/src/ml_dsa.rs) implement tag 21, canonical PDA creation, replacement and rent funding.
- [Bank](runtime/src/bank.rs) filters admission before ranking and samples keys into [epoch stakes](runtime/src/epoch_stakes.rs). Development genesis enables registration and leaves enforcement and voting off.
- [Votor](votor/src/event_handler/pq.rs) joins replay and direct finalization. The [signed vote history](votor/src/vote_history_storage.rs) records the vote account and block before signing.
- [Messages and proof checks](votor-messages/src/pq.rs) implement the fragment layout and both stake thresholds. The [validator service](core/src/pq_finality.rs) signs, verifies, and saves the newest qualifying vote set per epoch.
- The [two-validator test](local-cluster/tests/pq_finality.rs) requires both equal-weight validators to send and receive votes. The message tests include a fixed OpenSSL ML-DSA-44 signature. The SDK signs the same payload with the default empty context.

**Snapshot limitation on V4.** The snapshot format stays unchanged. Epoch
stakes contain the admitted vote accounts, but the selected keys live in
separate PDAs that may have rotated. A PDA's AccountsDB storage slot can
change during compaction. A restored bank recovers genesis selections from
the genesis config. Other historical selections require replay from before
the relevant epoch boundaries. Until both records are available, verification
of new proofs for those epochs waits. A signer also needs the record for its
own epoch. Missing records never reduce a quorum denominator. A missing proof
can prevent reporting indefinitely, even after new key caches are built.

## Review decisions

| Question | Proposed approach |
| --- | --- |
| Can we prototype before the SDK changes? | Yes. Share a fixed codec and PDA helper between the client and processor. Upstream the SDK variant before release. The pinned `solana-vote-interface` 10.0.0 ends at 19. Preserve tag 20 for [SIMD-0674](https://github.com/solana-foundation/solana-improvement-documents/pull/674) and explicitly encode 21. |
| What bytes do clients sign? | Propose little-endian slot and shred version, pure ML-DSA-44 with empty context. Confirm with cross-client vectors. The draft excludes shred version from signed bytes, so it only filters traffic. Raise cluster separation in the SIMD before freezing the wire format. |
| What makes a registration valid? | Use the canonical Vote-owned PDA and the exact 1,312-byte encoding. All bits in this public-key format are used. Confirm the predicate and the treatment of a closed and recreated vote address with the authors. The draft defines no proof of possession or PDA deletion. |
| How does a new or recovering verifier get history? | Persist one qualifying vote set per epoch. If vote history is missing, wait for a newly observed directly PQ-finalized block before resuming. A restored proof cannot release this hold. |
| How should applications consume this? | Start with a verifier library, a local certificate directory and status logs. Defer a public RPC commitment or Geyser API until consumers agree on the interface. |

## Suggested review and landing sequence

Start with PR 1. PRs 2–3 and the codec and verifier parts of PRs 4–5 can
then proceed in parallel using the same epoch fixtures. Enable live signing
only after verification and restart handling are testable.

### 1. Define the shared types, gates and test vectors

- Add independent registration, VAT enforcement and voting gates in
  `feature-set/src/lib.rs`. Expose registration through `svm-feature-set`.
  The draft still needs coordinated feature IDs. Keep disabled behavior
  unchanged and update all-features genesis fixtures.
- In `votor-messages`, define the signed payload, fragment codec and
  vote-account-based proof inputs. Use the existing `Block` pair of slot
  and block ID. Keep the verifier logic independent of a running validator.
- Check the [pinned SDK's raw signer](https://github.com/blueshift-gg/solana-sdk/blob/8259feca70875eac170ece593df7e24d16926744/ml-dsa-keypair/src/lib.rs)
  against [FIPS 204](https://csrc.nist.gov/pubs/fips/204/final) vectors and
  an independent verifier. Use dedicated key material and raw signatures.
  Transaction V2 typed signer addresses have no role here.
- Freeze test cases for registration, the 73-byte signed message, all three
  datagrams and two epoch records with different weights. Verify fixed
  signatures and round-trip randomized signing.

### 2. Register a key end to end on V4

- In `programs/vote/src/vote_processor.rs`, allow only active tag 21 to
  consume 1,316 bytes (LE u32 plus 1,312 raw bytes). Reject inactive or
  short input with `InvalidInstructionData`, ignore trailing bytes and
  preserve the 1,232-byte decoder limit for existing instructions.
- In `programs/vote/src/vote_state/mod.rs`, follow
  `deposit_delegator_rewards` for exact-version reading and borrow release
  before CPI. Check owner, size and actual initialized V4. The general
  handler converts older versions. Keep account 0 read-only, check the
  withdrawer signer at 2, writable System funder signer at 3 and System
  Program at 4. Allow 2 and 3 to coincide.
- Check writable account 1 against the canonical Vote Program PDA derived
  from `[vote_address, b"ML-DSA-44"]`. For an empty System account, top up
  only missing rent, allocate and assign with the PDA bump. For replacement,
  require Vote ownership and exactly 1,312 bytes. Write only the key.
  Ensure ordinary vote instructions, account parsers and stake caches never
  interpret these raw bytes as vote state.
- Add key generation, public-key export, a registration command using
  `cli/src/message_builder.rs` V1, and parsing in
  `transaction-status/src/parse_vote.rs`. Keep secrets off the transaction
  builder and out of logs.

**First demo** — register with shared and separate funders, retry without a
second charge, rotate, and show the vote account is byte-for-byte unchanged.
Test prefunding, incorrect account indices, owner, length, bump, missing
signatures, insufficient funds, legacy versions and vote-like key prefixes.

### 3. Freeze keys with VAT stake at the epoch boundary

- Resolve PDAs from the selecting Bank in
  `runtime/src/bank.rs::compute_new_epoch_caches_and_rewards`. Capture
  keys once registration is enabled. Only enforce eligibility under the VAT
  gate, **before** ranking in `vote/src/vote_account.rs::clone_and_filter_for_vat`.
  Preserve BLS, stake, balance and cutoff-tie rules. Reuse one result for
  rewards, VAT debits and epoch stakes. Align genesis, warps and VAT health
  estimates with this selection.
- Cache an immutable map of admitted vote addresses to keys alongside the
  BLS rank map in `runtime/src/epoch_stakes.rs`. Skip the cache in snapshot
  serialization. Use genesis for the initial selections and replay for later
  records. A current PDA alone cannot authenticate a historical selection.
- A write in epoch E is sampled entering E+1 and used in E+2. For a block
  in E, explicitly fetch `epoch_stakes(E)` and `epoch_stakes(E+1)`.
  `current_epoch_stakes()` indexes E+1 here.

**Acceptance** — an unregistered high-stake candidate yields its place to
the next eligible account only after enforcement. Check ties, fees, rewards,
fork-specific rotations, snapshot restore, and epoch-boundary lookup cost.

### 4. Verify proofs and persist reporting progress

- Put the pure tally and continuity logic in a small reusable module with
  explicit epoch-record and ancestry inputs. Wire storage and reporting into
  a separate service under `core`. Expose the last verified slot **and**
  block ID, plus the first gap, so callers can distinguish stalled progress.
- Group by exact block. Verify against E's key. Count each vote address
  once only if admitted with identical key bytes in both records. Apply
  each record's own weight to that same signer set. Require
  `5 × signed >= 3 × total` independently in both epochs using `u128`.
  Denominators include **all admitted stake**, even nonvoters, rotated keys
  and departing accounts. Avoid the BLS rank map's extra filters.
- Separate direct proof validity from reportability. Starting at voting
  activation, require a direct proof in every preceding epoch. Hold the
  last verified result across gaps. Only a direct proof from the missing
  epoch unlocks later epochs in order. Verify parent links before reporting
  ancestors. An ancestor cannot fill a gap.
- Persist only the latest qualifying list of votes for each epoch. Rebuild
  continuity from these locally verified certificates at startup. Do not
  persist partial tallies, epoch keys, gaps or verification progress separately.
  An old gap without a saved certificate needs replay if the Bank has already
  pruned the required epoch records. Never advance merely because a gap aged out.

**Acceptance** — 60/60 of 100 passes, 60/59 fails. Test unequal totals,
rounding, overflow, duplicates, rotation, insufficient overlap, forks, a
permanent gap and late recovery after restart beyond five epochs.

### 5. Carry V2 fragments on the existing Alpenglow socket

- Route envelope version 2 at `core/src/tvu.rs` ingress before BLS decoding
  and root-age filtering. Preserve V1 bytes and processing. Broadcast via
  the existing QUIC endpoint and feed local votes to the verifier once.
- Encode `version | chunk | shred version | slot | block ID | vote address`
  as a 76-byte header. Split the 2,420-byte signature into 1,080, 1,080
  and 260 bytes. Require exact datagram lengths 1,156, 1,156 and 336.
  Sign only `version | slot | block ID | vote address`.
- Reassemble out of order by peer, version, shred version, block and vote
  account. Bound per-peer and global memory, age and verification work.
  Handle duplicates, conflicting chunks and retries without double counting.
  Revisit the six-packet slot budget in `votor/src/voting_service.rs` and
  transport shaping for three more packets per direct vote. Protect V1 capacity.
- `votor/src/peer_list_updater.rs` targets staked peers. Exercise proof
  verification against externally supplied epoch records for offline clients.

**Acceptance** — test malformed lengths, wrong shred version, invalid
signatures, loss, reordering, mixed versions and saturation. Measure CPU,
memory, bandwidth, queue drops and BLS latency at maximum admission.

### 6. Sign only after replay and direct finalization

- In `votor/src/event_handler.rs`, capture `VotorEvent::Finalized` and
  `Block(CompletedBlock)` before root pruning. Join them by full block
  identity in either order on the event loop. A worker syncs and signs. `consensus_pool.rs` already
  recognizes fast finalization and the slow notarization-plus-finalization
  pair. Cover leader completion from broadcast as well as replay. A root or
  a local BLS vote alone is insufficient.
- Check activation at the block's slot, E admission and matching configured
  key. E+1 overlap governs counting only. Trace strictly decreasing parent
  slots and exact parent IDs via `Blockstore::get_slot_meta_for_block_id` to
  the last signed block. Allow identical retries. Defer on missing links
  and reject conflicting ancestry.
- Wire key configuration and service lifetime through `core/src/validator.rs`
  and `votor/src/votor.rs`. Append the latest vote account and PQ block to
  the existing signed vote history. Sync it before signing or broadcasting.
  If the record is missing after activation, withhold PQ votes until a new
  direct PQ certificate passes continuity checks. Require the next vote to
  follow that block. Operators must keep failover instances mutually exclusive.

**Acceptance** — exercise both slow certificate orders, fast plus slow
duplicates, failed replay, same-slot forks, pruned parents, signer mismatch,
concurrent failover and crashes before and after persistence and broadcast.

## Development commands

Use a dedicated key. The validator reads the SDK's 32-byte seed. The SDK
derives the FIPS key generation seed using
`SHA256("solana-ml-dsa-44-key-derive-v1" || seed)`. The registration command
reads the 1,312-byte public file. The fee payer funds rent.

```sh
solana-keygen new-ml-dsa-44 --outfile /secure/pq.key
solana vote-register-ml-dsa-44 "$VOTE_ACCOUNT" /secure/pq.key.pub \
  --authorized-withdrawer "$WITHDRAWER" --fee-payer "$PAYER"
```

Add `--pq-finality-keypair /secure/pq.key` to a voting validator, or
`--verify-pq-finality` for verification alone. Qualifying vote sets live in
`<ledger>/pq-finality/<shred-version>-<activation-slot>/<epoch>.cert`.
Treat this as trusted local validator state. The checksum detects corruption.
A file from an untrusted source requires independent certificate verification.
Keep failover signers mutually exclusive and share the latest signed vote
history. Recovery requires a newly verified certificate beyond the startup
root and previously saved proofs. Existing Alpenglow startup requirements
for the vote-history file remain in force. A fresh genesis without local
evidence of prior voting is treated as a first start.

## Rollout and release criteria

1. Run the full sequence on a short-epoch V4 development cluster. Then
   switch registration to V5, verify V4 rejection and repeat with the final
   SDK, feature IDs and cross-client vectors.
2. Enable registration first. Give operators time to register and configure
   signers. Compare projected VAT membership, charges and stake coverage
   across clients before enabling mandatory registration.
3. Enable VAT enforcement. Wait for two adjacent enforced records and
   confirm unchanged-key overlap and ready signers cover both thresholds
   with headroom before activating voting. This is a rollout recommendation.
4. On a community cluster compare exact records, signature verification,
   proof results and gap recovery across implementations. Monitor the last reported block,
   first missing epoch, both stake fractions, signing pauses and queue drops.
   Demonstrate that disabling the optional verifier or withholding an epoch's
   proofs leaves ordinary Alpenglow progress intact.
