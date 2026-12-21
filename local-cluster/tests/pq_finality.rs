//! Require both equal-weight validators to exchange V2 datagrams to certify a block.
use {
    agave_votor_messages::pq::Certificate,
    solana_account::Account,
    solana_feature_gate_interface::{Feature, create_account},
    solana_local_cluster::{
        integration_tests::{DEFAULT_NODE_STAKE, ValidatorKeys},
        local_cluster::{ClusterConfig, DEFAULT_MINT_LAMPORTS, LocalCluster},
    },
    solana_ml_dsa_keypair::MlDsa44Keypair,
    solana_net_utils::SocketAddrSpace,
    solana_signer::Signer,
    solana_vote::ml_dsa::registration_address,
    std::{
        collections::HashMap,
        fs, thread,
        time::{Duration, Instant},
    },
};

#[test]
fn test_pq_finalization_over_quic() {
    let tmp = tempfile::tempdir().unwrap();
    let mut config =
        ClusterConfig::new_with_equal_stakes(2, DEFAULT_MINT_LAMPORTS, DEFAULT_NODE_STAKE);
    let mut validators = Vec::new();
    let mut keys = HashMap::new();
    for validator in &mut config.validator_configs {
        let identity = ValidatorKeys::new();
        let vote = identity.vote_keypair.pubkey();
        let signer = MlDsa44Keypair::new();
        let seed = tempfile::NamedTempFile::new_in(tmp.path()).unwrap();
        fs::write(seed.path(), signer.seed()).unwrap();
        validator.pq_keypair = Some(seed.into_temp_path().keep().unwrap());
        keys.insert(vote, *signer.public_key());
        let mut registration = Account::empty(100_000_000, &solana_sdk_ids::vote::ID);
        registration.data = signer.public_key().to_vec();
        config
            .additional_accounts
            .push((registration_address(&vote).0, registration.into()));
        validators.push((identity, true));
    }
    config.validator_keys = Some(validators);
    for gate in [
        agave_feature_set::require_ml_dsa_44_for_vat::ID,
        agave_feature_set::pq_finalization_votes::ID,
    ] {
        config.additional_accounts.push((
            gate,
            create_account(
                &Feature {
                    activated_at: Some(0),
                },
                1_000_000,
            ),
        ));
    }
    let cluster = LocalCluster::new(&mut config, SocketAddrSpace::Unspecified);
    for node in cluster.validators.keys() {
        let path = cluster
            .ledger_path(node)
            .join("pq-finality")
            .join(format!("{}-0", cluster.shred_version()))
            .join("0.cert");
        let deadline = Instant::now() + Duration::from_secs(45);
        let bytes = loop {
            if let Ok(bytes) = fs::read(&path) {
                break bytes;
            }
            assert!(Instant::now() < deadline, "no PQ proof on {node}");
            thread::sleep(Duration::from_millis(200));
        };
        // The final 32 bytes are the local file checksum.
        let proof: Certificate =
            wincode::deserialize(&bytes[..bytes.len().checked_sub(32).unwrap()]).unwrap();
        assert!(proof.block.slot > 0);
        assert_eq!(proof.votes.len(), 2);
        assert!(proof.verify([2, 2], |address| Some([(keys.get(address)?, 1); 2])));
    }
}
