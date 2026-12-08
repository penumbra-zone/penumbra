//! `penumbra-consensus-simplex`: In-process Commonware-style Simplex BFT + `ligerito-wots` PQ
//! consensus + binary-field ZODA DA engine replacing Go CometBFT / `tower-abci`.

pub mod custody;
pub mod escrow;
pub mod launchpad;
pub mod p2p;
pub mod pq_transport;
pub mod proxy;
pub mod qmdb;
pub mod registry;
pub mod simplex;
pub mod watcher;
pub mod zoda;

pub use custody::{
    BitcoinTaprootCommittee, CustodyChain, CustodyError, FrostCustodySignature,
    StakeWeightedAllocation, ZcashFrostCommittee,
};
pub use escrow::{
    verify_dispute_verdict, BitcoinNestedEscrowRoom, DisputeClaim, DisputeVerdictCert,
    EscrowError, EscrowSettlementSignature, ZcashNestedEscrowRoom, SEAT_ALICE, SEAT_BOB,
    SEAT_PENUMBRA,
};
pub use launchpad::{
    BatchFillReceipt, BatchOrder, ChainTapeEvent, CurveTranche, CurveType, GovernanceAction,
    LaunchedToken, LaunchpadError, TokenCandle, TokenLaunchParams, TokenLaunchpad, TokenProposal,
};
pub use p2p::{
    P2pCommitInfo, P2pConsensusHandle, P2pMessage, P2pNodeConfig, P2pNodeSnapshot,
    spawn_p2p_simplex_node,
};
pub use proxy::{
    derive_keyless_vault_id, derive_operator_nft_asset_id, EscrowOperatorNft, EscrowProxyRegistry,
    EscrowProxyScope, EscrowSecurityBudget, EscrowSlashFault, KeylessEscrowVault,
    PendingProxyAnnouncement, ProxyError, SlashReceipt, UnbondingOperatorNft,
};
pub use qmdb::{verify_qmdb_inclusion, QmdbError, QmdbInclusionProof, QmdbOp, QmdbStore};
pub use registry::{
    generate_monogram_svg, validate_and_hash_icon, AssetOrigin, AssetTier, OnChainAssetMetadata,
    OnChainRegistry, OnChainRegistrySnapshot, RegistryError, VerifiedIconBlob, MAX_ICON_BYTES,
    RESERVED_TICKERS,
};
pub use watcher::{
    verify_bitcoin_deposit, verify_deposit_quorum, verify_deposit_quorum_via_proxy,
    verify_zcash_deposit, BitcoinChainSpec, DepositAttestation, DepositQuorumCert, WatcherError,
    ZcashChainSpec,
};
pub use simplex::{
    detect_equivocation, run_simplex_block_round, verify_finality_cert, ConsensusApp,
    ConsensusError, CustodyEpochInfo, PqPoolApp, SimplexBlockHeader, SimplexFinalityCert,
    SimplexValidatorNode, ValidatorIdentity,
};
pub use zoda::{
    encode_block_da, reconstruct_and_verify, verify_shard, ZodaConfig, ZodaEncodedBlock, ZodaError,
    ZodaShard,
};

#[cfg(test)]
mod tests {
    use super::*;
    use penumbra_pq_pool::{
        asset_id_from_denom, ExternalValueFlow, PqNote, PqShieldedPool, PqSpendKey, PqSwapBody,
        PqTransactionPlan, PqTxProver, SpendPlan,
    };

    #[test]
    fn test_7_validator_simplex_zoda_pq_pool_end_to_end() {
        // 1. Spin up 7 PQ Simplex validators (f = 2, 5/7 quorum, 5-of-7 FROST custody, k=3 n=7 ZODA)
        let mut nodes: Vec<SimplexValidatorNode> = (0..7usize)
            .map(|i| SimplexValidatorNode::new(i, [0x10u8 + i as u8; 32], 0, 2))
            .collect();
        let ids: Vec<ValidatorIdentity> = nodes.iter().map(|n| n.public_identity()).collect();
        let custody = CustodyEpochInfo::for_validators(
            0,
            ids.iter().map(|v| v.validator_id).collect(),
        );
        assert_eq!(custody.validator_count, 7);
        assert_eq!(custody.frost_threshold, 5);

        // 2. Build a real penumbra-2 PoolMigrate + FROST pZEC mint tx, then a Swap + Spend tx
        let um = asset_id_from_denom("upenumbra");
        let pzec = asset_id_from_denom("pZEC");
        let alice = PqSpendKey::from_seed([0xAAu8; 32]);
        let prover = PqTxProver::new();

        let mut app = PqPoolApp::new(PqShieldedPool::new(), 2);
        app.pool.set_turnstile_cap(um, 10_000_000);

        let note_um = PqNote::new(um, 1000, alice.address(0), [1u8; 32]);
        let plan1 = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![note_um.clone()],
            swaps: vec![],
            external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                asset_id: um,
                amount: 1000,
                penumbra1_nullifier: [0xABu8; 32],
            }],
        };
        let (tx1, _) = prover.prove_tx(&plan1, &app.pool.state_tree, &alice).unwrap();
        let tx1_bytes = postcard::to_allocvec(&tx1).unwrap();

        // Block 1 via 7-validator Simplex BFT + ZODA k=3, n=7!
        let (cert1, da1) = run_simplex_block_round(
            &mut app,
            &mut nodes,
            &ids,
            1,
            0,
            [0u8; 32],
            &[tx1_bytes.clone()],
            ZodaConfig::validators_7(),
        )
        .unwrap();
        assert_eq!(cert1.notarizations.len(), 7);
        assert_eq!(cert1.finalizations.len(), 7);
        assert_eq!(cert1.finalize_wire_bytes(), 7 * 144);

        // 3. Reconstruct 100% of Block 1's DA payload from ONLY 3 parity/non-consecutive shards (2, 4, 6)!
        let subset = vec![da1.shards[2].clone(), da1.shards[4].clone(), da1.shards[6].clone()];
        let recovered = reconstruct_and_verify(&cert1.header.zoda_root, &subset).unwrap();
        let recovered_txs: Vec<Vec<u8>> = postcard::from_bytes(&recovered).unwrap();
        assert_eq!(recovered_txs, vec![tx1_bytes]);

        // 4. Tampered ZODA shard MUST be rejected before notarizing!
        let mut bad_shard = da1.shards[0].clone();
        bad_shard.words[0] ^= 1;
        assert!(nodes[0].verify_da_and_notarize(&cert1.header, &bad_shard).is_err());

        // 5. Block 2: spend note_um -> DEX swap + FROST burn + triggers Tachyon epoch pruning at height=2!
        let plan2 = PqTransactionPlan {
            epoch: 0,
            spends: vec![SpendPlan { note: note_um, position: 0 }],
            outputs: vec![PqNote::new(um, 400, alice.address(1), [2u8; 32])],
            swaps: vec![PqSwapBody {
                asset_1: um,
                asset_2: pzec,
                delta_1_i: 590,
                delta_2_i: 0,
                swap_commitment: [0x33u8; 32],
            }],
            external_flows: vec![ExternalValueFlow::Fee { asset_id: um, amount: 10 }],
        };
        let (tx2, _) = prover.prove_tx(&plan2, &app.pool.state_tree, &alice).unwrap();
        let tx2_bytes = postcard::to_allocvec(&tx2).unwrap();

        let (cert2, _da2) = run_simplex_block_round(
            &mut app,
            &mut nodes,
            &ids,
            2,
            1,
            cert1.header.digest(),
            &[tx2_bytes],
            ZodaConfig::validators_7(),
        )
        .unwrap();
        assert_eq!(cert2.header.height, 2);
        // Tachyon epoch pruning fired at height 2!
        assert_eq!(app.last_pruned_epoch_nfs, 1);
        assert_eq!(app.pool.nullifiers.active_len(), 0);
        assert_eq!(app.pool.nullifiers.current_epoch, 1);

        // 6. Byzantine equivocation detection: validator 3 signs BOTH Nullify and Finalize for view 5 -> 144 B fault!
        let n_vote = nodes[3].sign_nullify(5);
        let mut dummy_hdr = cert2.header.clone();
        dummy_hdr.view = 5;
        let (f_vote, _) = nodes[3].sign_finalize_fast(&dummy_hdr);
        let fault = detect_equivocation(&ids[3], 5, &n_vote, &f_vote);
        assert!(fault.is_some());
    }

    #[test]
    fn test_frostito_5_of_7_zcash_and_bitcoin_custody_and_reshare() {
        // 1. Zcash Orchard (Pallas SpendAuthPoint): 5-of-7 DKG -> sign -> 5-of-7->6-of-11 reshare -> sign!
        let zec_e0 = ZcashFrostCommittee::run_dkg(0, 5, 7).unwrap();
        let sig0 = zec_e0.sign_withdrawal(&[1, 2, 4, 5, 7], b"pZEC-withdrawal-epoch0").unwrap();
        assert!(sig0.verified);
        assert_eq!(sig0.signature_bytes.len(), 64);

        let zec_e1 = zec_e0.reshare(1, 6, 11).unwrap();
        assert_eq!(zec_e0.group_key_bytes(), zec_e1.group_key_bytes(), "escrow key invariant across 5-of-7 -> 6-of-11 reshare");
        let sig1 = zec_e1.sign_withdrawal(&[1, 3, 5, 7, 9, 11], b"pZEC-withdrawal-epoch1").unwrap();
        assert!(sig1.verified);

        // 2. Bitcoin Taproot (secp256k1-tr BIP-340/341): 5-of-7 DKG -> sign!
        let btc_e0 = BitcoinTaprootCommittee::run_dkg(0, 5, 7).unwrap();
        let bsig = btc_e0.sign_withdrawal(&[1, 2, 3, 5, 6], b"pBTC-taproot-sighash-32bytes!!!!").unwrap();
        assert!(bsig.verified);
        assert_eq!(bsig.signature_bytes.len(), 64);
        assert!(btc_e0.taproot_p2tr_script_pubkey_hex().starts_with("5120"));
    }

    #[test]
    fn test_stake_weighted_67_of_100_escrow_dkg_epoch_reshare_and_coalition_gating() {
        // Epoch 0: 7 Penumbra validators with realistic PoS stakes summing to 100
        let epoch0_stakes = vec![
            (0, 30_000),
            (1, 22_000),
            (2, 16_000),
            (3, 12_000),
            (4, 10_000),
            (5, 6_000),
            (6, 4_000),
        ];
        let alloc0 = StakeWeightedAllocation::from_stakes(&epoch0_stakes, 100).unwrap();
        assert_eq!(alloc0.total_shares, 100);
        assert_eq!(alloc0.threshold, 67);
        assert_eq!(alloc0.share_indices_for_validators(&[0, 1, 2]).len(), 68);
        assert_eq!(alloc0.share_indices_for_validators(&[2, 3, 4, 5, 6]).len(), 48);

        // Run stake-weighted 67-of-100 DKG for BOTH Zcash Orchard (pZEC) and Bitcoin Taproot (pBTC)
        let zec0 = ZcashFrostCommittee::run_stake_weighted_dkg(0, alloc0.clone()).unwrap();
        let btc0 = BitcoinTaprootCommittee::run_stake_weighted_dkg(0, alloc0).unwrap();
        let btc_spk_e0 = btc0.taproot_p2tr_script_pubkey_hex();
        assert_eq!(btc_spk_e0.len(), 68); // "5120" + 64 hex chars

        // 5 small validators holding only 48% stake MUST be rejected!
        assert!(matches!(
            zec0.sign_withdrawal_by_validators(&[2, 3, 4, 5, 6], b"pZEC-minority-attempt"),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 48 })
        ));
        assert!(matches!(
            btc0.sign_withdrawal_by_validators(&[2, 3, 4, 5, 6], b"pBTC-minority-attempt-32bytes!!!"),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 48 })
        ));

        // 3 large validators holding 68% stake MUST succeed with 1 standard 64-byte Schnorr sig!
        let zsig0 = zec0
            .sign_withdrawal_by_validators(&[0, 1, 2], b"pZEC-stake-weighted-epoch0")
            .unwrap();
        assert!(zsig0.verified);
        assert_eq!(zsig0.signature_bytes.len(), 64);

        let bsig0 = btc0
            .sign_withdrawal_by_validators(&[0, 1, 2], b"pBTC-stake-weighted-epoch0-32b!!")
            .unwrap();
        assert!(bsig0.verified);
        assert_eq!(bsig0.signature_bytes.len(), 64);

        // Epoch 1: Stake shifts dramatically! New validator #7 joins with 28% stake, validator #0 drops to 10%!
        let epoch1_stakes = vec![
            (0, 10_000),
            (1, 18_000),
            (2, 14_000),
            (3, 12_000),
            (4, 10_000),
            (5, 5_000),
            (6, 3_000),
            (7, 28_000),
        ];
        let alloc1 = StakeWeightedAllocation::from_stakes(&epoch1_stakes, 100).unwrap();
        assert_eq!(alloc1.share_indices_for_validators(&[0, 1, 2]).len(), 42);
        assert_eq!(alloc1.share_indices_for_validators(&[1, 2, 3, 7]).len(), 72);

        // Dealerless key-preserving epoch reshare using Epoch 0's >=67% coalition [0, 1, 2]
        let zec1 = zec0
            .reshare_stake_weighted(1, alloc1.clone(), &[0, 1, 2])
            .unwrap();
        let btc1 = btc0
            .reshare_stake_weighted(1, alloc1, &[0, 1, 2])
            .unwrap();

        // EXACT SAME L1 escrow addresses preserved on BOTH Zcash Orchard and Bitcoin Taproot!
        assert_eq!(zec0.group_key_bytes(), zec1.group_key_bytes());
        assert_eq!(btc0.group_key_bytes(), btc1.group_key_bytes());
        assert_eq!(btc_spk_e0, btc1.taproot_p2tr_script_pubkey_hex());

        // Old coalition [0, 1, 2] now only has 42% stake -> REJECTED in Epoch 1!
        assert!(matches!(
            zec1.sign_withdrawal_by_validators(&[0, 1, 2], b"pZEC-stale-coalition"),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 42 })
        ));
        assert!(matches!(
            btc1.sign_withdrawal_by_validators(&[0, 1, 2], b"pBTC-stale-coalition-32bytes!!!!"),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 42 })
        ));

        // New Epoch 1 >=67% coalition [1, 2, 3, 7] (72% stake, including new validator #7) -> SUCCEEDS!
        let zsig1 = zec1
            .sign_withdrawal_by_validators(&[1, 2, 3, 7], b"pZEC-stake-weighted-epoch1")
            .unwrap();
        assert!(zsig1.verified);
        assert_eq!(zsig1.signature_bytes.len(), 64);

        let bsig1 = btc1
            .sign_withdrawal_by_validators(&[1, 2, 3, 7], b"pBTC-stake-weighted-epoch1-32b!!")
            .unwrap();
        assert!(bsig1.verified);
        assert_eq!(bsig1.signature_bytes.len(), 64);
    }

    #[test]
    fn test_ibcv2_evm_bridge_with_qmdb_mmr_inclusion_proof() {
        // End-to-end zero-Cosmos-IBCv1 EVM bridge test:
        // Ethereum L1 (chain 1) USDC deposit -> penumbra-2 Ligerito HVZK -> Base L2 (chain 8453)
        // withdrawal -> committed into pure-Rust QMDB -> verified via BLAKE3 MMR inclusion proof!
        let usdc = asset_id_from_denom("USDC");
        let eth_usdc_contract = [0xA0u8; 20];
        let base_usdc_contract = [0x83u8; 20];
        let alice = PqSpendKey::from_seed([0xE1u8; 32]);
        let prover = PqTxProver::new();
        let mut pool = PqShieldedPool::new();

        // 1. Inbound IBC v2 deposit from Ethereum L1 (evm_chain_id=1, packet_seq=0)
        let note_in = PqNote::new(usdc, 500_000, alice.address(0), [0x11u8; 32]);
        let (tx_in, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![note_in.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV2EvmMint {
                        evm_chain_id: 1,
                        token_contract: eth_usdc_contract,
                        asset_id: usdc,
                        amount: 500_000,
                        packet_seq: 0,
                        evm_state_proof_hash: [0xEEu8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx(&tx_in).unwrap();

        // Replay of the exact same (evm_chain_id=1, packet_seq=0) MUST fail!
        assert!(pool.apply_tx(&tx_in).is_err());

        // 2. Outbound IBC v2 burn to Base L2 (evm_chain_id=8453) with 272 B WOTS+C spend auth
        let bob_evm = [0xB0u8; 20];
        let (tx_out, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: note_in,
                        position: 0,
                    }],
                    outputs: vec![PqNote::new(usdc, 199_990, alice.address(1), [0x22u8; 32])],
                    swaps: vec![],
                    external_flows: vec![
                        ExternalValueFlow::IbcV2EvmBurn {
                            evm_chain_id: 8453,
                            token_contract: base_usdc_contract,
                            asset_id: usdc,
                            amount: 300_000,
                            recipient_evm_addr: bob_evm,
                        },
                        ExternalValueFlow::Fee {
                            asset_id: usdc,
                            amount: 10,
                        },
                    ],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx(&tx_out).unwrap();
        assert_eq!(pool.pending_ibcv2_packets.len(), 1);
        let pkt = &pool.pending_ibcv2_packets[0];
        assert_eq!(pkt.evm_chain_id, 8453);
        assert_eq!(pkt.amount, 300_000);
        assert_eq!(pkt.qmdb_key(), b"ibcv2/packets/8453/0");

        // 3. Commit outbound packet into pure-Rust QMDB and verify BLAKE3 MMR inclusion proof!
        let tmp = std::env::temp_dir().join(format!(
            "penumbra2-ibcv2-qmdb-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let mut db = QmdbStore::open(&tmp).unwrap();
        let pkt_bytes = postcard::to_allocvec(pkt).unwrap();
        db.put(pkt.qmdb_key(), pkt_bytes.clone()).unwrap();
        let qmdb_root = db.commit().unwrap();
        let proof = db.prove_inclusion(&pkt.qmdb_key()).unwrap();
        assert!(verify_qmdb_inclusion(&qmdb_root, &pkt.qmdb_key(), &pkt_bytes, &proof));

        // 1-bit amount tamper MUST fail Ethereum light-client QMDB MMR verification!
        let mut tampered = pkt_bytes.clone();
        tampered[0] ^= 1;
        assert!(!verify_qmdb_inclusion(&qmdb_root, &pkt.qmdb_key(), &tampered, &proof));
        let _ = std::fs::remove_dir_all(&tmp);
    }
}
