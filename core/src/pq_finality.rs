//! SIMD-0772 voting and optional verification, isolated from the BLS worker.
use {
    agave_bls_sigverify::bls_sigverifier::NUM_SLOTS_FOR_VERIFY,
    agave_votor::votor::PqVoting,
    agave_votor_messages::{
        consensus_message::Block,
        pq::{Certificate, Continuity, Reassembler, Tally, Vote},
    },
    agave_votor_transport::endpoint::{Datagram, EgressMessage},
    crossbeam_channel::{Receiver, bounded, select_biased},
    log::{error, info, warn},
    lru::LruCache,
    solana_clock::{Epoch, Slot},
    solana_gossip::cluster_info::ClusterInfo,
    solana_ml_dsa_keypair::MlDsa44Keypair,
    solana_pubkey::Pubkey,
    solana_runtime::{
        bank::{Bank, MAX_ALPENGLOW_VOTE_ACCOUNTS},
        bank_forks::SharableBanks,
    },
    std::{
        collections::BTreeMap,
        fs::{self, File},
        io::{self, Read, Write},
        num::NonZeroUsize,
        path::{Path, PathBuf},
        sync::{
            Arc, RwLock,
            atomic::{AtomicBool, Ordering},
        },
        thread::{Builder, JoinHandle},
        time::Duration,
    },
    tokio::sync::mpsc,
    zeroize::Zeroizing,
};

const MAX_CERT_BYTES: usize = 6 << 20;
const MAX_ACTIVE_BLOCKS: usize = 32;

fn read_signer(path: &Path) -> io::Result<MlDsa44Keypair> {
    let mut file = File::open(path)?;
    let mut seed = Zeroizing::new([0; 32]);
    file.read_exact(seed.as_mut())?;
    if file.read(&mut [0])? != 0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "expected a 32-byte ML-DSA seed",
        ));
    }
    Ok(MlDsa44Keypair::from_seed(&seed))
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn(
    vote_account: Pubkey,
    key_path: Option<PathBuf>,
    dir: PathBuf,
    banks: SharableBanks,
    cluster: Arc<ClusterInfo>,
    fragments: Receiver<Datagram>,
    egress: mpsc::Sender<EgressMessage>,
    exit: Arc<AtomicBool>,
) -> Result<(JoinHandle<()>, Option<PqVoting>), String> {
    let signer = key_path
        .as_deref()
        .map(read_signer)
        .transpose()
        .map_err(|e| format!("PQ finality keypair: {e}"))?;
    let latest_certificate = Arc::new(RwLock::new(None));
    let (sender, mut local) = bounded(64);
    let shred_version = cluster.my_shred_version();
    let voting = signer.as_ref().map(|key| {
        let public_key = *key.public_key();
        let identity = cluster.clone();
        // A rollback to genesis or to before activation is not a fresh start
        // if this ledger already collected proofs on this network.
        let prefix = format!("{shred_version}-");
        let prior_proofs = match fs::read_dir(&dir) {
            Ok(mut entries) => entries.any(|entry| {
                entry.map_or(true, |entry| {
                    entry.file_name().to_string_lossy().starts_with(&prefix)
                })
            }),
            Err(err) => err.kind() != io::ErrorKind::NotFound,
        };
        PqVoting {
            prior_proofs,
            eligible: Arc::new(move |bank: &Bank| {
                bank.feature_set.snapshot().pq_finalization_votes
                    && bank.epoch_stakes(bank.epoch()).is_some_and(|record| {
                        record
                            .ml_dsa_keys()
                            .and_then(|keys| keys.get(&vote_account))
                            == Some(&public_key)
                            && record
                                .stakes()
                                .vote_accounts()
                                .get(&vote_account)
                                .is_some_and(|account| *account.node_pubkey() == identity.id())
                    })
            }),
            votes: sender,
            latest_certificate: latest_certificate.clone(),
        }
    });
    if voting.is_none() {
        local = crossbeam_channel::never();
    }
    let run = move || {
        let mut reassembly = Reassembler::default();
        let mut verifier = None;
        // The first votes in a new epoch may precede its first rooted bank.
        let mut waiting = std::collections::VecDeque::new();
        while !exit.load(Ordering::Relaxed) {
            // Only requests durably recorded by Votor may reach the signer.
            let vote = select_biased! {
                recv(local) -> request => {
                    let (Ok(request), Some(key)) = (request, signer.as_ref()) else { break };
                    let block = match request.into_synced_block(cluster.id()) {
                        Ok(block) => block,
                        Err(err) => {
                            error!("Could not sync PQ vote history: {err:?}");
                            continue;
                        }
                    };
                    let Ok(vote) = Vote::sign(block, vote_account, key) else {
                        error!("Failed to sign PQ finalization vote for {block:?}");
                        continue;
                    };
                    if let Ok(permits) = egress.try_reserve_many(3) {
                        for (permit, packet) in permits.zip(vote.fragments(shred_version)) {
                            permit.send(EgressMessage::Broadcast(packet.into()));
                        }
                    } else {
                        warn!("PQ vote egress unavailable at slot {}", block.slot);
                    }
                    Some(vote)
                },
                recv(fragments) -> packet => {
                    let Ok(packet) = packet else { break };
                    let Some(vote) = reassembly.push(packet.peer_pubkey, &packet.message, shred_version)
                        else { continue };
                    Some(vote)
                },
                default(Duration::from_millis(200)) => None,
            };
            let bank = banks.root();
            let vote = match vote {
                Some(incoming)
                    if bank.epoch_schedule().get_epoch(incoming.block.slot) > bank.epoch() =>
                {
                    let epoch = bank.epoch_schedule().get_epoch(incoming.block.slot);
                    if epoch == bank.epoch().saturating_add(1)
                        && incoming.block.slot <= bank.slot().saturating_add(NUM_SLOTS_FOR_VERIFY)
                        && bank
                            .epoch_stakes(epoch)
                            .is_some_and(|r| r.vote_account_stake(&incoming.vote_account) > 0)
                    {
                        if waiting.len() >= MAX_ALPENGLOW_VOTE_ACCOUNTS * 2 {
                            waiting.pop_front();
                        }
                        waiting.push_back(incoming);
                    }
                    continue;
                }
                other => other,
            };
            let Some(start) = bank
                .feature_set
                .activated_slot(&agave_feature_set::pq_finalization_votes::ID)
            else {
                continue;
            };
            let verifier = verifier.get_or_insert_with(|| {
                Verifier::restore(&bank, start, dir.join(format!("{shred_version}-{start}")))
            });
            let ready = waiting
                .iter()
                .take_while(|v| bank.epoch_schedule().get_epoch(v.block.slot) <= bank.epoch())
                .count();
            for vote in waiting.drain(..ready).chain(vote) {
                if let Some(block) = verifier.accept(&bank, vote) {
                    info!(
                        "PQ finalized {block:?}, first unproven epoch {}",
                        verifier.progress.first_missing()
                    );
                    // Never release a history-loss hold using a certificate read from disk.
                    if block.slot > verifier.startup_slot {
                        *latest_certificate.write().unwrap() = Some(block);
                    }
                }
            }
        }
    };
    let handle = Builder::new()
        .name("solPqFinality".into())
        .spawn(run)
        .map_err(|err| err.to_string())?;
    Ok((handle, voting))
}

fn count_vote(bank: &Bank, epoch: Epoch, tally: &mut Tally, vote: Vote) -> Option<Certificate> {
    let current = bank.epoch_stakes(epoch)?;
    let next = bank.epoch_stakes(epoch.checked_add(1)?)?;
    let account = vote.vote_account;
    tally.add(
        vote,
        (
            current.ml_dsa_keys()?.get(&account)?,
            current.vote_account_stake(&account),
        ),
        (
            next.ml_dsa_keys()?.get(&account)?,
            next.vote_account_stake(&account),
        ),
        [current.total_stake(), next.total_stake()],
    )
}

// Only for locally produced, checksummed files. Both pruned records and
// snapshots without a historical key cache require the original verification.
fn recheck_saved_proof(bank: &Bank, epoch: Epoch, cert: &Certificate) -> bool {
    let (Some(current), Some(next)) = (
        bank.epoch_stakes(epoch),
        bank.epoch_stakes(epoch.saturating_add(1)),
    ) else {
        return true;
    };
    let (Some(current_keys), Some(next_keys)) = (current.ml_dsa_keys(), next.ml_dsa_keys()) else {
        return true;
    };
    cert.verify([current.total_stake(), next.total_stake()], |address| {
        Some([
            (
                current_keys.get(address)?,
                current.vote_account_stake(address),
            ),
            (next_keys.get(address)?, next.vote_account_stake(address)),
        ])
    })
}

struct Verifier {
    dir: PathBuf,
    activation: Slot,
    startup_slot: Slot,
    progress: Continuity,
    certified: BTreeMap<Epoch, Slot>,
    tallies: LruCache<Block, Tally>,
}

impl Verifier {
    fn restore(bank: &Bank, activation: Slot, dir: PathBuf) -> Self {
        let first = bank.epoch_schedule().get_epoch(activation);
        let mut this = Self {
            dir,
            activation,
            startup_slot: bank.slot(),
            progress: Continuity::new(first),
            certified: BTreeMap::new(),
            tallies: LruCache::new(NonZeroUsize::new(MAX_ACTIVE_BLOCKS).unwrap()),
        };
        // These are trusted local outputs, never files received from peers.
        // Only the newest qualifying set of votes per epoch is necessary.
        if let Ok(entries) = fs::read_dir(&this.dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().is_none_or(|ext| ext != "cert") {
                    continue;
                }
                let Some(epoch) = path
                    .file_stem()
                    .and_then(|s| s.to_str()?.parse::<Epoch>().ok())
                else {
                    continue;
                };
                if epoch < first {
                    continue;
                }
                match load_certificate(&path) {
                    Ok(cert)
                        if cert.block.slot >= activation
                            && bank.epoch_schedule().get_epoch(cert.block.slot) == epoch =>
                    {
                        // A local proof can be ahead of the snapshot. Even if
                        // a recheck fails, it is never a new recovery proof.
                        this.startup_slot = this.startup_slot.max(cert.block.slot);
                        if !recheck_saved_proof(bank, epoch, &cert) {
                            warn!("Ignoring unverifiable local PQ certificate {path:?}");
                            continue;
                        }
                        this.progress.record(epoch, cert.block);
                        this.certified.insert(epoch, cert.block.slot);
                    }
                    _ => warn!("Ignoring invalid local PQ certificate {path:?}"),
                }
            }
        }
        this
    }

    fn accept(&mut self, bank: &Bank, vote: Vote) -> Option<Block> {
        let block = vote.block;
        let epoch = bank.epoch_schedule().get_epoch(block.slot);
        if block.slot < self.activation
            || block.slot > bank.slot().saturating_add(NUM_SLOTS_FOR_VERIFY)
            || self
                .certified
                .get(&epoch)
                .is_some_and(|slot| *slot >= block.slot)
        {
            return None;
        }
        // Invalid signatures cannot allocate a tally or evict a valid partial proof.
        let cert = if let Some(tally) = self.tallies.get_mut(&block) {
            let cert = count_vote(bank, epoch, tally, vote)?;
            self.tallies.pop(&block);
            cert
        } else {
            let mut tally = Tally::new(block);
            let result = count_vote(bank, epoch, &mut tally, vote);
            if result.is_none() && !tally.is_empty() {
                self.tallies.put(block, tally);
            }
            result?
        };
        if let Err(err) = save_certificate(&self.dir, epoch, &cert) {
            error!("Could not persist PQ certificate for {block:?}: {err}");
            return None;
        }
        self.certified.insert(epoch, block.slot);
        self.progress.record(epoch, block)
    }
}

fn save_certificate(dir: &Path, epoch: Epoch, cert: &Certificate) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{epoch}.tmp"));
    let bytes = wincode::serialize(cert).map_err(io::Error::other)?;
    let mut file = File::create(&tmp)?;
    file.write_all(&bytes)?;
    file.write_all(solana_sha256_hasher::hash(&bytes).as_ref())?;
    file.sync_all()?;
    fs::rename(tmp, dir.join(format!("{epoch}.cert")))?;
    #[cfg(unix)]
    File::open(dir)?.sync_all()?;
    Ok(())
}

fn load_certificate(path: &Path) -> io::Result<Certificate> {
    let mut bytes = Vec::new();
    File::open(path)?
        .take((MAX_CERT_BYTES + 33) as u64)
        .read_to_end(&mut bytes)?;
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "invalid PQ certificate");
    if bytes.len() > MAX_CERT_BYTES + 32 {
        return Err(bad());
    }
    let (body, checksum) = bytes.split_at(bytes.len().checked_sub(32).ok_or_else(bad)?);
    if solana_sha256_hasher::hash(body).as_ref() != checksum {
        return Err(bad());
    }
    let config = wincode::config::Configuration::default()
        .with_preallocation_size_limit::<MAX_CERT_BYTES>()
        .with_deserialization_size_limit::<MAX_CERT_BYTES>();
    let cert: Certificate = wincode::config::deserialize(body, config).map_err(io::Error::other)?;
    if cert.votes.is_empty()
        || cert.votes.len() > MAX_ALPENGLOW_VOTE_ACCOUNTS
        || cert.votes.iter().any(|vote| vote.block != cert.block)
    {
        return Err(bad());
    }
    Ok(cert)
}

#[cfg(test)]
mod tests {
    use {
        super::*,
        solana_account::Account,
        solana_hash::Hash,
        solana_runtime::genesis_utils::{activate_feature, create_genesis_config_with_leader},
        solana_signer::Signer,
        solana_vote::ml_dsa::registration_address,
    };

    #[test]
    fn test_pq_verifier_persists_only_complete_proofs() {
        let dir = tempfile::tempdir().unwrap();
        let mut genesis = create_genesis_config_with_leader(10_000_000, &Pubkey::new_unique(), 100);
        let address = genesis.voting_keypair.pubkey();
        let signer = MlDsa44Keypair::from_seed(&[4; 32]);
        let mut account = Account::empty(1, &solana_sdk_ids::vote::ID);
        account.data = signer.public_key().to_vec();
        genesis
            .genesis_config
            .accounts
            .insert(registration_address(&address).0, account);
        for gate in [
            agave_feature_set::require_ml_dsa_44_for_vat::ID,
            agave_feature_set::pq_finalization_votes::ID,
        ] {
            activate_feature(&mut genesis.genesis_config, gate);
        }
        let bank = Bank::new_for_tests(&genesis.genesis_config);
        let mut verifier = Verifier::restore(&bank, 0, dir.path().to_owned());
        let block = Block {
            slot: 2,
            block_id: Hash::new_unique().into(),
        };
        let vote = Vote::sign(block, address, &signer).unwrap();
        let mut forged = vote.clone();
        forged.signature[0] ^= 1;
        assert!(verifier.accept(&bank, forged).is_none());
        let path = dir.path().join("0.cert");
        assert!(!path.exists());
        assert_eq!(verifier.accept(&bank, vote.clone()), Some(block));
        assert_eq!(load_certificate(&path).unwrap().votes, vec![vote.clone()]);
        let mut restored = Verifier::restore(&bank, 0, dir.path().to_owned());
        assert_eq!(restored.progress.latest(), Some(block));
        assert!(restored.accept(&bank, vote).is_none());

        // A rollback to an older snapshot must not turn a previously
        // verified proof into a fresh certificate for history-loss recovery.
        let later = Block {
            slot: bank.epoch_schedule().get_first_slot_in_epoch(1),
            block_id: Hash::new_unique().into(),
        };
        let proof = Certificate {
            block: later,
            votes: vec![Vote::sign(later, address, &signer).unwrap()],
        };
        save_certificate(dir.path(), 1, &proof).unwrap();
        let restored = Verifier::restore(&bank, 0, dir.path().to_owned());
        assert_eq!(restored.startup_slot, later.slot);
        assert_eq!(restored.progress.latest(), Some(later));

        fs::write(path, b"torn write").unwrap();
        let mut restored = Verifier::restore(&bank, 0, dir.path().to_owned());
        assert_eq!(restored.startup_slot, later.slot);
        assert_eq!(restored.progress.latest(), None);
        let gap_vote = Vote::sign(block, address, &signer).unwrap();
        assert_eq!(restored.accept(&bank, gap_vote), Some(later));
        assert_eq!(restored.progress.first_missing(), 2);
    }
}
