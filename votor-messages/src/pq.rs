//! SIMD-0772 post-quantum finalization votes.
//!
//! The QUIC envelope is independent of the V1 BLS message codec. The
//! signature authenticates the block and vote address, not the fragment
//! number or shred version. Neither peer identity nor receipt of all three
//! fragments authenticates a vote.
use {
    crate::consensus_message::Block,
    lru::LruCache,
    ml_dsa::{EncodedVerifyingKey, MlDsa44, Signature, VerifyingKey},
    solana_hash::Hash,
    solana_ml_dsa_keypair::MlDsa44Keypair,
    solana_pubkey::Pubkey,
    solana_signer::SignerError,
    std::{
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
}
