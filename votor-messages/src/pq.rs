//! SIMD-0772 post-quantum finalization votes and direct proofs.
//!
//! The QUIC envelope is independent of the V1 BLS message codec. The
//! signature authenticates the block and vote address, not the fragment
//! number or shred version. Neither peer identity nor receipt of all three
//! fragments authenticates a vote.
use {
    crate::consensus_message::Block,
    lru::LruCache,
    ml_dsa::{EncodedVerifyingKey, MlDsa44, Signature, VerifyingKey},
    solana_clock::Epoch,
    solana_hash::Hash,
    solana_ml_dsa_keypair::MlDsa44Keypair,
    solana_pubkey::Pubkey,
    solana_signer::SignerError,
    std::{
        collections::{BTreeMap, HashSet},
        num::NonZeroUsize,
        time::{Duration, Instant},
    },
    wincode::{SchemaRead, SchemaWrite},
};

/// The first byte of every PQ datagram and signed message.
pub const VERSION: u8 = 2;
/// The registration PDA's raw FIPS 204 public key.
pub type PublicKey = [u8; 1312];
const HEADER: usize = 76;
const CHUNKS: [std::ops::Range<usize>; 3] = [0..1080, 1080..2160, 2160..2420];

/// An ML-DSA-44 vote. Callers must verify it against the block epoch's key.
#[derive(Clone, Debug, Eq, PartialEq, SchemaRead, SchemaWrite)]
pub struct Vote {
    /// The directly finalized and replayed block.
    pub block: Block,
    /// Vote account that registered the signing key.
    pub vote_account: Pubkey,
    /// Raw ML-DSA-44 signature.
    pub signature: [u8; 2420],
}

fn payload(block: Block, vote_account: Pubkey) -> [u8; 73] {
    let mut bytes = [0; 73];
    bytes[0] = VERSION;
    bytes[1..9].copy_from_slice(&block.slot.to_le_bytes());
    bytes[9..41].copy_from_slice(block.block_id.as_bytes());
    bytes[41..].copy_from_slice(vote_account.as_ref());
    bytes
}

impl Vote {
    /// Sign after the validator's durable ancestry check.
    pub fn sign(
        block: Block,
        vote_account: Pubkey,
        signer: &MlDsa44Keypair,
    ) -> Result<Self, SignerError> {
        let signature = signer.try_sign(&payload(block, vote_account))?;
        Ok(Self {
            block,
            vote_account,
            signature,
        })
    }

    /// Verify the signed fields using pure ML-DSA-44 with an empty context.
    pub fn verify(&self, key: &PublicKey) -> bool {
        let Ok(signature) = Signature::<MlDsa44>::try_from(self.signature.as_slice()) else {
            return false;
        };
        let encoded = EncodedVerifyingKey::<MlDsa44>::from(*key);
        VerifyingKey::<MlDsa44>::decode(&encoded).verify_with_context(
            &payload(self.block, self.vote_account),
            &[],
            &signature,
        )
    }

    /// Encode the three QUIC datagrams with exact, unprefixed chunk lengths.
    pub fn fragments(&self, shred_version: u16) -> [Vec<u8>; 3] {
        let message = payload(self.block, self.vote_account);
        std::array::from_fn(|chunk| {
            let signature = &self.signature[CHUNKS[chunk].clone()];
            let mut bytes = Vec::with_capacity(HEADER.saturating_add(signature.len()));
            bytes.extend_from_slice(&[VERSION, chunk as u8]);
            bytes.extend_from_slice(&shred_version.to_le_bytes());
            bytes.extend_from_slice(&message[1..]);
            bytes.extend_from_slice(signature);
            bytes
        })
    }
}

struct PartialVote {
    started: Instant,
    received: u8,
    signature: Box<[u8; 2420]>,
}

impl Default for PartialVote {
    fn default() -> Self {
        Self {
            started: Instant::now(),
            received: 0,
            signature: Box::new([0; 2420]),
        }
    }
}

type PeerVotes = LruCache<(u16, Block, Pubkey), PartialVote>;

/// Bound unfinished votes both globally and per peer, including when all
/// fragments are malformed or some fragments never arrive.
pub struct Reassembler {
    peers: LruCache<Pubkey, PeerVotes>,
}

impl Default for Reassembler {
    fn default() -> Self {
        // Accommodate turnover across two 2,000-validator admission sets.
        Self {
            peers: LruCache::new(NonZeroUsize::new(4096).unwrap()),
        }
    }
}

impl Reassembler {
    /// Accept a fragment, yielding an unverified vote when all pieces arrive.
    pub fn push(&mut self, peer: Pubkey, bytes: &[u8], shred_version: u16) -> Option<Vote> {
        let header = bytes.first_chunk::<HEADER>()?;
        if header[0] != VERSION || header[2..4] != shred_version.to_le_bytes() {
            return None;
        }
        let chunk = header[1];
        let range = CHUNKS.get(usize::from(chunk))?.clone();
        let signature = &bytes[HEADER..];
        if signature.len() != range.len() {
            return None;
        }

        let block = Block {
            slot: u64::from_le_bytes(header[4..12].try_into().ok()?),
            block_id: Hash::new_from_array(header[12..44].try_into().ok()?).into(),
        };
        let vote_account = Pubkey::new_from_array(header[44..].try_into().ok()?);
        let key = (shred_version, block, vote_account);
        let pending = self
            .peers
            .get_or_insert_mut(peer, || LruCache::new(NonZeroUsize::new(8).unwrap()));
        let vote = pending.get_or_insert_mut(key, PartialVote::default);
        if vote.started.elapsed() > Duration::from_secs(2) {
            *vote = PartialVote::default();
        }
        let bit = 1u8 << chunk;
        if vote.received & bit != 0 {
            // Never splice two different signatures for a retransmitted vote.
            if &vote.signature[range] != signature {
                pending.pop(&key);
            }
            return None;
        }
        vote.signature[range].copy_from_slice(signature);
        vote.received |= bit;
        if vote.received != 0b111 {
            return None;
        }
        Some(Vote {
            block,
            vote_account,
            signature: *pending.pop(&key)?.signature,
        })
    }
}

/// A direct proof for a block. An imported certificate needs all of the
/// signature, stake and continuity checks applied to live votes.
#[derive(Clone, Debug, Eq, PartialEq, SchemaRead, SchemaWrite)]
pub struct Certificate {
    /// The common block.
    pub block: Block,
    /// Distinct votes meeting both thresholds.
    pub votes: Vec<Vote>,
}

impl Certificate {
    /// Verify a complete direct proof using authenticated E and E+1 records.
    /// The lookup must supply each vote account's (key, stake) in that order.
    /// The totals must include all admitted stake in the respective epochs.
    /// Reject any duplicate or invalid vote, even after reaching quorum.
    /// Epoch continuity is a separate check.
    pub fn verify<'a>(
        &self,
        totals: [u64; 2],
        mut lookup: impl FnMut(&Pubkey) -> Option<[(&'a PublicKey, u64); 2]>,
    ) -> bool {
        let mut quorum = Quorum::default();
        for vote in &self.votes {
            let Some([current, next]) = lookup(&vote.vote_account) else {
                return false;
            };
            if vote.block != self.block || !quorum.count(vote, current, next, totals) {
                return false;
            }
        }
        quorum.reached(totals)
    }
}

#[derive(Default)]
struct Quorum {
    seen: HashSet<Pubkey>,
    signed: [u128; 2],
}

impl Quorum {
    fn count(
        &mut self,
        vote: &Vote,
        current: (&PublicKey, u64),
        next: (&PublicKey, u64),
        totals: [u64; 2],
    ) -> bool {
        if self.seen.contains(&vote.vote_account)
            || current.1 == 0
            || next.1 == 0
            || current.0 != next.0
            || !vote.verify(current.0)
        {
            return false;
        }
        let signed = [
            self.signed[0].saturating_add(u128::from(current.1)),
            self.signed[1].saturating_add(u128::from(next.1)),
        ];
        if signed[0] > u128::from(totals[0]) || signed[1] > u128::from(totals[1]) {
            return false;
        }
        self.seen.insert(vote.vote_account);
        self.signed = signed;
        true
    }

    fn reached(&self, totals: [u64; 2]) -> bool {
        self.signed.iter().zip(totals).all(|(signed, total)| {
            total != 0 && signed.saturating_mul(5) >= u128::from(total).saturating_mul(3)
        })
    }
}

/// Incrementally verify a direct proof against two fixed epoch records.
pub struct Tally {
    block: Block,
    quorum: Quorum,
    votes: Vec<Vote>,
    complete: bool,
}

impl Tally {
    /// Start a tally for the exact slot and block ID.
    pub fn new(block: Block) -> Self {
        Self {
            block,
            quorum: Quorum::default(),
            votes: Vec::new(),
            complete: false,
        }
    }

    /// Whether no valid vote has been counted. Only nonempty tallies need
    /// to occupy space in the verifier's bounded block cache.
    pub fn is_empty(&self) -> bool {
        self.quorum.seen.is_empty()
    }

    /// Supply the vote account's registered key and stake from E and E+1,
    /// plus both **full** admitted totals. Use the same records throughout.
    /// Returns the direct proof once, when both thresholds are first met.
    pub fn add(
        &mut self,
        vote: Vote,
        current: (&PublicKey, u64),
        next: (&PublicKey, u64),
        totals: [u64; 2],
    ) -> Option<Certificate> {
        if self.complete
            || vote.block != self.block
            || !self.quorum.count(&vote, current, next, totals)
        {
            return None;
        }
        self.votes.push(vote);
        if self.quorum.reached(totals) {
            self.complete = true;
            Some(Certificate {
                block: self.block,
                votes: std::mem::take(&mut self.votes),
            })
        } else {
            None
        }
    }
}

/// Direct proofs can arrive out of order. Keep the furthest proof for each
/// pending epoch and never advance over an unproved epoch.
pub struct Continuity {
    activation: Epoch,
    first_missing: Epoch,
    latest: Option<Block>,
    pending: BTreeMap<Epoch, Block>,
}

impl Continuity {
    /// Start at the activation epoch, with no proofs yet.
    pub fn new(activation_epoch: Epoch) -> Self {
        Self {
            activation: activation_epoch,
            first_missing: activation_epoch,
            latest: None,
            pending: BTreeMap::new(),
        }
    }

    /// Record a verified direct proof and return the highest newly
    /// reportable block. Callers must derive the epoch from the block slot
    /// and reject slots before activation.
    pub fn record(&mut self, epoch: Epoch, block: Block) -> Option<Block> {
        if epoch < self.activation {
            return None;
        }
        let old = self.latest;
        if epoch < self.first_missing {
            self.advance(block);
        } else {
            self.pending
                .entry(epoch)
                .and_modify(|pending| {
                    if pending.slot < block.slot {
                        *pending = block;
                    }
                })
                .or_insert(block);
            while let Some(next) = self.pending.remove(&self.first_missing) {
                self.advance(next);
                self.first_missing = self.first_missing.saturating_add(1);
            }
        }
        self.latest.filter(|_| old != self.latest)
    }

    fn advance(&mut self, block: Block) {
        if self.latest.is_none_or(|latest| latest.slot < block.slot) {
            self.latest = Some(block);
        }
    }

    /// Highest block with a verified direct proof and continuous epoch coverage.
    pub fn latest(&self) -> Option<Block> {
        self.latest
    }

    /// First epoch still requiring a direct proof.
    pub fn first_missing(&self) -> Epoch {
        self.first_missing
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(slot: u64) -> Block {
        Block {
            slot,
            block_id: Hash::new_from_array([0x42; 32]).into(),
        }
    }

    #[test]
    fn test_pq_signed_payload_and_datagrams() {
        let signer = MlDsa44Keypair::from_seed(&[0x12; 32]);
        let account = Pubkey::new_from_array([0x33; 32]);
        let block = block(0x0807_0605_0403_0201);
        let message = payload(block, account);
        assert_eq!(message[..9], [2, 1, 2, 3, 4, 5, 6, 7, 8]);
        assert_eq!(message[9..41], [0x42; 32]);
        assert_eq!(message[41..], [0x33; 32]);
        // OpenSSL ML-DSA-44, hexseed=SHA256("solana-ml-dsa-44-key-derive-v1"
        // || [0x12; 32]), signing these 73 bytes with deterministic:1 and
        // an empty context.
        let reference = Vote {
            block,
            vote_account: account,
            signature: *include_bytes!("../test-vectors/ml-dsa-44-vote.sig"),
        };
        assert!(reference.verify(signer.public_key()));
        let vote = Vote::sign(block, account, &signer).unwrap();
        assert!(vote.verify(signer.public_key()));
        let fragments = vote.fragments(0x1234);
        assert_eq!(fragments.each_ref().map(Vec::len), [1156, 1156, 336]);
        for (index, fragment) in fragments.iter().enumerate() {
            assert_eq!(fragment[..4], [2, index as u8, 0x34, 0x12]);
            assert_eq!(fragment[4..76], message[1..]);
        }
        assert_eq!(fragments[0][76..], vote.signature[..1080]);
        assert_eq!(fragments[1][76..], vote.signature[1080..2160]);
        assert_eq!(fragments[2][76..], vote.signature[2160..]);
        let mut altered = vote.clone();
        altered.vote_account = Pubkey::default();
        assert!(!altered.verify(signer.public_key()));
        let mut altered = vote.clone();
        altered.block.slot = 0;
        assert!(!altered.verify(signer.public_key()));
        let mut altered = vote;
        altered.block.block_id = crate::consensus_message::BlockId::default();
        assert!(!altered.verify(signer.public_key()));
    }

    #[test]
    fn test_pq_reassembly_rejects_malformed_and_isolates_peers() {
        let peer = Pubkey::new_from_array([1; 32]);
        let other = Pubkey::new_from_array([2; 32]);
        let vote = Vote {
            block: block(10),
            vote_account: Pubkey::new_from_array([3; 32]),
            signature: [5; 2420],
        };
        let [a, b, c] = vote.fragments(33);
        let mut parts = Reassembler::default();
        for data in [&a, &b, &c] {
            for len in [0, 75, 76, data.len().saturating_sub(1)] {
                assert!(parts.push(peer, &data[..len], 33).is_none());
            }
            let mut long = data.clone();
            long.push(0);
            assert!(parts.push(peer, &long, 33).is_none());
            assert!(parts.push(peer, data, 34).is_none());
        }
        let mut malformed = a.clone();
        malformed[0] = 1;
        assert!(parts.push(peer, &malformed, 33).is_none());
        malformed[0] = VERSION;
        malformed[1] = 3;
        assert!(parts.push(peer, &malformed, 33).is_none());
        assert!(parts.peers.is_empty());
        assert!(parts.push(peer, &c, 33).is_none());
        assert!(parts.push(peer, &a, 33).is_none());
        assert!(parts.push(peer, &a, 33).is_none());
        assert!(parts.push(other, &b, 33).is_none());
        let mut other_block = b.clone();
        other_block[12] ^= 1;
        assert!(parts.push(peer, &other_block, 33).is_none());
        assert_eq!(parts.push(peer, &b, 33), Some(vote.clone()));

        // A conflicting chunk discards partial state. A retry can still finish.
        let mut conflict = a.clone();
        conflict[76] ^= 1;
        assert!(parts.push(peer, &a, 33).is_none());
        assert!(parts.push(peer, &conflict, 33).is_none());
        assert!(parts.push(peer, &b, 33).is_none());
        assert!(parts.push(peer, &c, 33).is_none());
        assert_eq!(parts.push(peer, &a, 33), Some(vote));
    }

    #[test]
    fn test_pq_reassembly_expiry_and_eviction() {
        let peer = Pubkey::new_from_array([4; 32]);
        let address = Pubkey::new_from_array([5; 32]);
        let mut parts = Reassembler::default();
        let mut vote = Vote {
            block: block(0),
            vote_account: address,
            signature: [9; 2420],
        };
        for slot in 0..9 {
            vote.block.slot = slot;
            assert!(parts.push(peer, &vote.fragments(1)[0], 1).is_none());
        }
        let pending = parts.peers.get_mut(&peer).unwrap();
        assert_eq!(pending.len(), 8);
        assert!(!pending.contains(&(1, block(0), address)));
        let partial = pending.get_mut(&(1, block(8), address)).unwrap();
        partial.started = Instant::now().checked_sub(Duration::from_secs(3)).unwrap();
        let [a, b, c] = vote.fragments(1);
        assert!(parts.push(peer, &b, 1).is_none());
        assert!(parts.push(peer, &c, 1).is_none());
        assert_eq!(parts.push(peer, &a, 1), Some(vote));
    }

    #[test]
    fn test_pq_exact_threshold_in_each_epoch() {
        let signer = MlDsa44Keypair::from_seed(&[1; 32]);
        let key = signer.public_key();
        let address = Pubkey::new_from_array([6; 32]);
        let vote = Vote::sign(block(3), address, &signer).unwrap();
        for (weights, totals, expected) in [
            ([60, 60], [100, 100], true),
            ([60, 59], [100, 100], false),
            ([59, 60], [100, 100], false),
            ([3, 5], [5, 9], false),
            ([3, 6], [5, 9], true),
            ([0, 1], [0, 1], false),
            ([u64::MAX, u64::MAX], [u64::MAX; 2], true),
        ] {
            let mut tally = Tally::new(vote.block);
            let proof = tally.add(vote.clone(), (key, weights[0]), (key, weights[1]), totals);
            assert_eq!(proof.is_some(), expected);
        }
    }

    #[test]
    fn test_pq_proof_distinct_accounts_and_key_rotation() {
        let signer = MlDsa44Keypair::from_seed(&[3; 32]);
        let key = signer.public_key();
        let other = MlDsa44Keypair::from_seed(&[4; 32]);
        let first = Vote::sign(block(3), Pubkey::new_from_array([7; 32]), &signer).unwrap();
        let second = Vote::sign(block(3), Pubkey::new_from_array([8; 32]), &other).unwrap();
        let mut tally = Tally::new(first.block);
        assert!(
            tally
                .add(first.clone(), (key, 80), (other.public_key(), 90), [100; 2])
                .is_none()
        );
        let mut forged = first.clone();
        forged.signature[0] ^= 1;
        assert!(
            tally
                .add(forged, (key, 100), (key, 100), [100; 2])
                .is_none()
        );
        let wrong_block = Vote::sign(block(4), first.vote_account, &signer).unwrap();
        assert!(
            tally
                .add(wrong_block, (key, 100), (key, 100), [100; 2])
                .is_none()
        );
        assert!(tally.is_empty());
        for _ in 0..2 {
            assert!(
                tally
                    .add(first.clone(), (key, 50), (key, 40), [100; 2])
                    .is_none()
            );
        }
        assert!(!tally.is_empty());
        let proof = tally
            .add(
                second.clone(),
                (other.public_key(), 10),
                (other.public_key(), 20),
                [100; 2],
            )
            .unwrap();
        assert_eq!(proof.votes, [first.clone(), second]);
        assert_eq!(proof.block, first.block);
        assert!(tally.add(first, (key, 50), (key, 40), [100; 2]).is_none());
        let bytes = wincode::serialize(&proof).unwrap();
        assert_eq!(wincode::deserialize::<Certificate>(&bytes).unwrap(), proof);
    }

    #[test]
    fn test_pq_verify_imported_proof() {
        let signer = MlDsa44Keypair::from_seed(&[5; 32]);
        let key = signer.public_key();
        let address = Pubkey::new_from_array([9; 32]);
        let vote = Vote::sign(block(7), address, &signer).unwrap();
        let lookup =
            |vote_account: &Pubkey| (*vote_account == address).then_some([(key, 60), (key, 30)]);
        let mut proof = Certificate {
            block: vote.block,
            votes: vec![vote.clone()],
        };
        let bytes = wincode::serialize(&proof).unwrap();
        let restored: Certificate = wincode::deserialize(&bytes).unwrap();
        assert!(restored.verify([100, 50], lookup));
        assert!(!restored.verify([100, 51], lookup));
        assert!(!restored.verify([100, 50], |_| None));
        proof.votes.push(vote);
        assert!(!proof.verify([100, 50], lookup));
        proof.votes.pop();
        proof.votes[0].signature[0] ^= 1;
        assert!(!proof.verify([100, 50], lookup));
        proof.votes.clear();
        assert!(!proof.verify([0, 0], lookup));
    }

    #[test]
    fn test_pq_epoch_gaps_and_late_proofs() {
        let mut chain = Continuity::new(7);
        assert_eq!(chain.record(6, block(61)), None);
        assert_eq!(chain.record(8, block(80)), None);
        assert_eq!(chain.record(8, block(83)), None);
        assert_eq!(chain.record(8, block(82)), None);
        assert_eq!(chain.latest(), None);
        assert_eq!(chain.first_missing(), 7);
        assert_eq!(chain.record(7, block(70)), Some(block(83)));
        assert_eq!(chain.record(7, block(72)), None);
        assert_eq!(chain.record(8, block(89)), Some(block(89)));
        assert_eq!(chain.record(11, block(110)), None);
        assert_eq!(chain.record(10, block(100)), None);
        assert_eq!(chain.first_missing(), 9);
        assert_eq!(chain.latest(), Some(block(89)));
        assert_eq!(chain.record(9, block(90)), Some(block(110)));
        assert_eq!(chain.first_missing(), 12);
        assert_eq!(chain.record(11, block(110)), None);
    }
}
