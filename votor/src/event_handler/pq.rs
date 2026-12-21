//! SIMD-0772 signing decisions are serialized with ordinary vote-history writes.
//! A direct certificate and a successful replay are both required, in either order.
use {
    crate::{
        event::{CompletedBlock, VotorEvent},
        voting_utils::VotingContext,
        votor::{PqRequest, PqVoting},
    },
    agave_votor_messages::consensus_message::{Block, BlockId},
    solana_clock::Slot,
    solana_ledger::blockstore::Blockstore,
    solana_pubkey::Pubkey,
    std::collections::BTreeMap,
};

// Hold only block identities, never entire frozen banks. If the missing half
// arrives after eviction we skip that block rather than guessing its status.
const MAX_PENDING: usize = 4096;
// Limit disk work on the BLS event loop. A later descendant can pick up
// an interrupted walk using the exact chain segment already checked.
const MAX_PARENT_READS: usize = 32;

#[derive(Default, Clone, Copy)]
struct Observation {
    replayed: bool,
    finalized: bool,
    parent: Option<Block>,
}

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum SigningState {
    FirstVote,
    LastVote(Block),
    // Missing history on an already active network. A cached certificate
    // from before the loss cannot be used to leave this state.
    AwaitCertificateAfter(Slot),
}

impl SigningState {
    fn restore(
        last_vote: Option<(Pubkey, Block)>,
        vote_account: Pubkey,
        already_active: bool,
        baseline: Slot,
    ) -> Self {
        match last_vote {
            Some((account, block)) if account == vote_account => Self::LastVote(block),
            _ if already_active => {
                warn!("PQ voting paused pending a new PQ finalization certificate");
                Self::AwaitCertificateAfter(baseline)
            }
            _ => Self::FirstVote,
        }
    }

    fn anchor(self, latest_certificate: Option<Block>) -> Option<Block> {
        match self {
            Self::FirstVote => None,
            Self::LastVote(block) => Some(block),
            Self::AwaitCertificateAfter(slot) => latest_certificate.filter(|cert| cert.slot > slot),
        }
    }

    fn may_vote(
        self,
        candidate: Block,
        latest_certificate: Option<Block>,
        mut parent: impl FnMut(Block) -> Option<Block>,
    ) -> bool {
        let Some(anchor) = self.anchor(latest_certificate) else {
            return self == Self::FirstVote;
        };
        let mut descendant = candidate;
        while descendant.slot > anchor.slot {
            let Some(prev) = parent(descendant) else {
                return false;
            };
            if prev.slot >= descendant.slot || prev.block_id == BlockId::default() {
                return false;
            }
            descendant = prev;
        }
        descendant == anchor
    }
}

pub(super) struct PqSigner {
    hooks: PqVoting,
    identity: Pubkey,
    state: SigningState,
    pending: BTreeMap<Block, Observation>,
    checked_segment: Option<(Block, Block)>,
}

impl PqSigner {
    pub(super) fn new(hooks: PqVoting, vctx: &VotingContext) -> Self {
        let root = vctx.sharable_banks.root();
        let state = SigningState::restore(
            vctx.vote_history.last_pq_vote,
            vctx.vote_account_pubkey,
            hooks.prior_proofs
                || (root.slot() > 0 && root.feature_set.snapshot().pq_finalization_votes),
            root.slot(),
        );
        Self {
            hooks,
            state,
            identity: vctx.vote_history.node_pubkey,
            pending: BTreeMap::new(),
            checked_segment: None,
        }
    }

    pub(super) fn on_event(
        &mut self,
        event: &VotorEvent,
        vctx: &mut VotingContext,
        blockstore: &Blockstore,
    ) {
        if !matches!(event, VotorEvent::Block(_) | VotorEvent::Finalized { .. }) {
            return;
        }
        // SetIdentity restores a different file. Never combine observations or
        // sign using a stale history across a hot spare transition.
        if vctx.vote_history.node_pubkey != vctx.cluster_info.id() {
            return;
        }
        if self.identity != vctx.vote_history.node_pubkey {
            self.pending.clear();
            self.checked_segment = None;
            self.identity = vctx.vote_history.node_pubkey;
            let root = vctx.sharable_banks.root();
            let latest = *self.hooks.latest_certificate.read().unwrap();
            self.state = SigningState::restore(
                vctx.vote_history.last_pq_vote,
                vctx.vote_account_pubkey,
                self.hooks.prior_proofs || root.feature_set.snapshot().pq_finalization_votes,
                latest.map_or(root.slot(), |cert| cert.slot.max(root.slot())),
            );
        }
        let (block, replayed, parent) = match event {
            VotorEvent::Block(CompletedBlock { slot, bank }) => {
                let Some(block_id) = bank.block_id() else {
                    return;
                };
                if *slot != bank.slot() || !bank.is_frozen() || !(self.hooks.eligible)(bank) {
                    return;
                }
                (
                    Block {
                        slot: *slot,
                        block_id,
                    },
                    true,
                    bank.parent_block_id().map(|block_id| Block {
                        slot: bank.parent_slot(),
                        block_id,
                    }),
                )
            }
            VotorEvent::Finalized { block, .. } => (*block, false, None),
            _ => return,
        };
        if block.slot == 0
            || block.block_id == BlockId::default()
            || vctx.wait_to_vote_slot.is_some_and(|slot| block.slot < slot)
            || matches!(self.state, SigningState::LastVote(last) if block.slot <= last.slot)
        {
            return;
        }
        if !self.observe(block, replayed, parent) {
            return;
        }
        let latest = *self.hooks.latest_certificate.read().unwrap();
        let mut reads = 0;
        let mut checked_to = block;
        if !self.state.may_vote(block, latest, |child| {
            // Only links already validated by may_vote can enter the cache.
            checked_to = child;
            if let Some((start, end)) = self.checked_segment
                && child == start
                && self
                    .state
                    .anchor(latest)
                    .is_some_and(|anchor| end.slot >= anchor.slot)
            {
                return Some(end);
            }
            // Replay verified the block marker against its parent. Reuse
            // that link on the hot path without keeping the bank alive.
            if let Some(parent) = self.pending.get(&child).and_then(|entry| entry.parent) {
                return Some(parent);
            }
            // SlotMeta includes UpdateParent changes. Query by the exact child
            // block ID so a duplicate slot cannot substitute its parent.
            if reads == MAX_PARENT_READS {
                return None;
            }
            reads = reads.saturating_add(1);
            let (meta, _) = blockstore
                .get_slot_meta_for_block_id(child.slot, child.block_id.to_hash())
                .ok()??;
            Some(Block {
                slot: meta.parent_slot?,
                block_id: meta.parent_block_id,
            })
        }) {
            if checked_to.slot < block.slot && checked_to.block_id != BlockId::default() {
                self.checked_segment = Some((block, checked_to));
            }
            return;
        }
        self.checked_segment = None;

        // The event loop is the sole writer. Every later BLS save includes
        // this reservation, even if the PQ queue or storage failed.
        vctx.vote_history.last_pq_vote = Some((vctx.vote_account_pubkey, block));
        self.state = SigningState::LastVote(block);
        let storage = vctx.vote_history_storage.as_ref();
        if let Err(err) = vctx.vote_history.save(storage, &vctx.identity_keypair) {
            error!("Could not persist PQ vote for {block:?}, withholding signature: {err}");
            return;
        }
        let request = PqRequest {
            block,
            vote_account: vctx.vote_account_pubkey,
            identity: self.identity,
            storage: vctx.vote_history_storage.clone(),
        };
        if let Err(err) = self.hooks.votes.try_send(request) {
            warn!("Could not enqueue PQ vote for {block:?}: {err}");
        }
    }

    fn observe(&mut self, block: Block, replayed: bool, parent: Option<Block>) -> bool {
        let observation = self.pending.entry(block).or_default();
        observation.parent = observation.parent.or(parent);
        observation.replayed |= replayed;
        observation.finalized |= !replayed;
        let ready = observation.replayed && observation.finalized;
        if self.pending.len() > MAX_PENDING {
            self.pending.pop_first();
        }
        ready
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pq_ancestry_checks_every_block_id() {
        let anchor = Block::new_unique(5);
        let parent = Block::new_unique(8);
        let target = Block::new_unique(11);
        let state = SigningState::LastVote(anchor);
        let parents = BTreeMap::from([(parent, anchor), (target, parent)]);
        assert!(state.may_vote(target, None, |b| parents.get(&b).copied()));
        assert!(state.may_vote(anchor, None, |_| None));
        assert!(!state.may_vote(Block::new_unique(5), None, |_| None));
        assert!(!state.may_vote(target, None, |_| None));
        assert!(!state.may_vote(target, None, |_| Some(Block::new_unique(5))));
        assert!(!state.may_vote(target, None, Some));
        assert!(!state.may_vote(parent, None, |_| Some(target)));
        assert!(!state.may_vote(target, None, |_| Some(Block::new_unique(4))));
    }

    #[test]
    fn test_pq_history_loss_waits_for_new_certificate() {
        let account = Pubkey::new_unique();
        let certificate = Block::new_unique(20);
        let candidate = Block::new_unique(21);
        let recovered = SigningState::restore(None, account, true, 18);
        assert!(!recovered.may_vote(candidate, None, |_| Some(certificate)));
        assert!(!recovered.may_vote(candidate, Some(Block::new_unique(18)), |_| None));
        assert!(!recovered.may_vote(candidate, Some(certificate), |_| None));
        assert!(
            !recovered.may_vote(candidate, Some(certificate), |_| Some(Block::new_unique(
                20
            )))
        );
        assert!(recovered.may_vote(candidate, Some(certificate), |_| Some(certificate)));
        assert_eq!(
            SigningState::restore(None, account, false, 0),
            SigningState::FirstVote
        );
        assert_eq!(
            SigningState::restore(Some((account, candidate)), account, true, 22),
            SigningState::LastVote(candidate)
        );
        assert_eq!(
            SigningState::restore(Some((Pubkey::new_unique(), candidate)), account, true, 22),
            SigningState::AwaitCertificateAfter(22)
        );
    }
}
