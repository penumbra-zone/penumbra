//! `penumbra-consensus-simplex`: In-process Commonware-style Simplex BFT + `ligerito-wots` PQ
//! consensus + binary-field ZODA DA engine replacing Go CometBFT / `tower-abci`.

pub mod chat;
pub mod custody;
pub mod escrow;
pub mod evm_bridge;
pub mod launchpad;
pub mod margin;
pub mod market;
pub mod p2p;
pub mod perps;
pub mod pq_transport;
pub mod proxy;
pub mod qmdb;
pub mod quantum_recovery;
pub mod registry;
pub mod replicated;
pub mod simplex;
pub mod tournament;
pub mod watcher;
#[cfg(feature = "poker-escrow")]
pub mod zkvm_escrow;
pub mod zoda;

pub use chat::{
    ChannelSnapshot, ChatError, ChatMessageView, OwnershipTierProof, TieredSyndicateChat,
    CHAT_TIERS_BPS,
};
pub use custody::{
    BitcoinTaprootCommittee, CustodyChain, CustodyError, FrostCustodySignature,
    StakeWeightedAllocation, ZcashFrostCommittee,
};
pub use escrow::{
    verify_dispute_verdict, BitcoinNestedEscrowRoom, DisputeClaim, DisputeVerdictCert,
    EscrowError, EscrowSettlementSignature, ZcashNestedEscrowRoom, SEAT_ALICE, SEAT_BOB,
    SEAT_PENUMBRA,
};
pub use evm_bridge::{
    evm_testnet_by_id, parse_evm_address, parse_evm_tx_hash, supported_evm_testnets,
    verify_evm_deposit_rpc, EvmBridgeError, EvmTestnetSpec, VerifiedEvmReceipt,
    CHAIN_ID_ARB_SEPOLIA, CHAIN_ID_BASE_SEPOLIA, CHAIN_ID_BSC_TESTNET, CHAIN_ID_ETH_SEPOLIA,
};
pub use launchpad::{
    treasury_asset_spec, BatchFillReceipt, BatchOrder, ChainTapeEvent, CharterMode, CurveTranche,
    CurveType, DerivativeKind, DerivativePosition, DividendDeclaration, GovernanceAction,
    LaunchedToken, LaunchpadError, LegalEntityAttestation, TokenCandle, TokenLaunchParams,
    TokenLaunchpad, TokenProposal, TreasuryHolding, VocCharterState, VocSubscriberEntry,
};
pub use margin::{
    LendingMarginEngine, LendingOffer, MarginError, MarginMarket, MarginSnapshot,
    MarginVaultPosition, MarketLiquiditySummary, MatchedLoanSlice,
};
pub use tournament::{
    LqtAssetGauge, LqtDelegatorEntry, LqtEpochSummary, LqtLpLeaderboardEntry, LqtSnapshot,
    PqLiquidityTournamentEngine, TournamentError, ValidatorBuilderRank,
};
pub use market::{
    compute_juror_vote_commit, round_parameters, subcourt_for_category, swap_asset_to_quote,
    swap_to_um_micro, AppealCrowdfund, BuyListingReceipt, CourtRoundState, CourtRuling,
    CreateListingParams, DisputeCase, DrawnJurorSeat, EncryptedListing, EncryptedMarketplace,
    EscrowFloatMetrics, EscrowGovernanceConfig, JurorProfile, MarketError, MarketOrder,
    MarketOrderStatus, RegisterGuildParams, SealedEvidenceItem, SplitProposal, SubcourtInfo,
    SyndicateGuild, VendorProfile, VendorReview, ALLOWED_MARKET_QUOTES, BUYER_FILING_BOND_BPS,
    MAX_COOPERATIVE_FEE_BPS, R1_FEE_BPS, R1_JURORS, R2_FEE_BPS, R2_JURORS, R3_FEE_BPS, R3_JURORS,
    SETTLEMENT_FEE_BPS,
};
pub use p2p::{
    EPOCH_UPPER_DEPTH, P2pCommitInfo, P2pConsensusHandle, P2pMessage, P2pNodeConfig,
    P2pNodeSnapshot, spawn_p2p_simplex_node,
};
pub use replicated::{
    epoch_announce_digest, epoch_seed_for, spawn_replicated_simplex_driver,
    validator_bonsai_keypair_from_seed, validator_bonsai_pk_from_seed, verify_consensus_fault,
    verify_epoch_announce, ArchivedReplicatedBlock, ConsensusFaultEvidence, EpochAnnouncePayload,
    ReplicatedConsensusHandle, ReplicatedFinalizedBlock, ReplicatedP2pConfig, ReplicatedWireMsg,
    effective_max_block_pq_bytes, effective_max_block_pq_txs, MAX_BLOCK_PQ_BYTES, MAX_BLOCK_PQ_TXS,
};
pub use perps::{
    PerpError, PerpMarket, PerpPositionHandle, PerpProofSummary, PerpSnapshot, ShieldedPerpEngine,
};
pub use proxy::{
    derive_keyless_vault_id, derive_operator_nft_asset_id, EscrowOperatorNft, EscrowProxyRegistry,
    EscrowProxyScope, EscrowSecurityBudget, EscrowSlashFault, KeylessEscrowVault,
    PendingProxyAnnouncement, ProxyError, SlashReceipt, UnbondingOperatorNft,
};
pub use qmdb::{verify_qmdb_inclusion, QmdbError, QmdbInclusionProof, QmdbOp, QmdbStore};
pub use quantum_recovery::{
    bip341_tagged_hash, derive_orchard_qr_keys, orchard_prf_expand, prove_quantum_recovery_hvzk,
    verify_quantum_recovery_hvzk, Bip341PqTapLeaf, Gf32ShamirVault, OrchardQrMetadata,
    QuantumRecoveryProof, QuantumRecoveryStatement,
};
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
pub use ligerito_wots::consensus::NotarizeVote;
pub use simplex::{
    detect_equivocation, run_simplex_block_round, verify_finality_cert, ConsensusApp,
    ConsensusError, CustodyEpochInfo, PqPoolApp, SimplexBlockHeader, SimplexFinalityCert,
    SimplexValidatorNode, ValidatorIdentity,
};
#[cfg(feature = "poker-escrow")]
pub use zkvm_escrow::{
    commit_poker_initial_state, poker_pvm_program_id, prove_poker_pvm_escrow,
    verify_poker_pvm_escrow, PokerActionStep, PokerHandSpec, ZkVmEscrowError, ZkVmPokerProof,
    ZkVmTraceStep,
};
pub use zoda::{
    encode_block_da, encode_vss, encode_vss_with_seed, reconstruct_and_verify, reconstruct_vss,
    verify_shard, verify_vss_shard, ZodaConfig, ZodaEncodedBlock, ZodaError, ZodaShard,
    ZodaVssCommitment, ZodaVssDeal, ZodaVssShard, ZODA_VSS_CHECKS,
};

#[cfg(test)]
mod tests {
    use super::*;
    use penumbra_pq_pool::{
        asset_id_from_denom, blake3_hash, ExternalValueFlow, PqNote, PqShieldedPool, PqSpendKey,
        PqSwapBody, PqTransactionPlan, PqTxProver, SpendPlan,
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
            // funded through a devnet bridge mint: public PoolMigrateIn is refused by every node
            // (migration enters via a penumbra-1 burn and a consensus mint)
            external_flows: vec![ExternalValueFlow::FrostBridgeMint {
                chain_tag: "zcash-orchard".into(),
                asset_id: um,
                amount: 1000,
                source_txid: [0xABu8; 32],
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
        assert_eq!(
            cert1.finalize_wire_bytes(),
            7 * (ligerito_wots::consensus::FINALIZE_FAST_BODY_BYTES
                + ids[0].registration.path_len() * 16)
        );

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
        pool.apply_tx_with_policy(&tx_in, penumbra_pq_pool::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // Replay of the exact same (evm_chain_id=1, packet_seq=0) MUST fail!
        assert!(pool.apply_tx_with_policy(&tx_in, penumbra_pq_pool::pool::TxApplyPolicy::test_fixtures()).is_err());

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
        pool.apply_tx_with_policy(&tx_out, penumbra_pq_pool::pool::TxApplyPolicy::test_fixtures()).unwrap();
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

    #[test]
    fn test_adversarial_consensus_zoda_qmdb_custody_escrow_proxy_launchpad_registry() {
        // 1. Simplex BFT: single Byzantine validator vote-stuffing (5 copies of validator 0) & OOB index MUST fail!
        let mut nodes: Vec<SimplexValidatorNode> = (0..7usize)
            .map(|i| SimplexValidatorNode::new(i, [0x40u8 + i as u8; 32], 0, 2))
            .collect();
        let ids: Vec<ValidatorIdentity> = nodes.iter().map(|n| n.public_identity()).collect();
        let da = encode_block_da(b"adversarial-block-da", ZodaConfig::validators_7()).unwrap();
        let hdr = SimplexBlockHeader {
            height: 1,
            view: 0,
            parent_hash: [0u8; 32],
            app_state_root: [1u8; 32],
            zoda_root: da.zoda_root,
            da_payload_bytes: 20,
            tx_count: 1,
        };
        let n0 = nodes[0].verify_da_and_notarize(&hdr, &da.shards[0]).unwrap();
        let (f0, _) = nodes[0].sign_finalize_fast(&hdr);
        let stuffed_cert = SimplexFinalityCert {
            header: hdr.clone(),
            notarizations: vec![(0, n0.clone()); 5],
            finalizations: vec![(0, f0.clone()); 5],
            notarize_verify_ms: 0.0,
            finalize_verify_ms: 0.0,
        };
        assert!(
            matches!(
                verify_finality_cert(&stuffed_cert, &ids),
                Err(ConsensusError::InvalidNotarizationQuorum)
            ),
            "vote stuffing by a single validator MUST be rejected"
        );
        let oob_cert = SimplexFinalityCert {
            header: hdr,
            notarizations: vec![(99, n0)],
            finalizations: vec![(99, f0)],
            notarize_verify_ms: 0.0,
            finalize_verify_ms: 0.0,
        };
        assert!(
            verify_finality_cert(&oob_cert, &ids).is_err(),
            "out-of-bounds validator index MUST fail cleanly without panicking"
        );

        // 2. ZODA poisoning resilience: forged shard at index 0 MUST NOT prevent reconstruction from k valid shards!
        let mut poisoned_shard = da.shards[0].clone();
        poisoned_shard.k = 999;
        poisoned_shard.words.clear();
        let mixed = vec![
            poisoned_shard,
            da.shards[1].clone(),
            da.shards[3].clone(),
            da.shards[5].clone(),
        ];
        let recovered = reconstruct_and_verify(&da.zoda_root, &mixed)
            .expect("valid k shards after a poisoned shard at index 0 MUST still reconstruct");
        assert_eq!(recovered, b"adversarial-block-da");

        // 3. QMDB stale/deleted-key MMR inclusion forgery MUST fail closed (active bitmap verification)!
        let tmp = std::env::temp_dir().join(format!(
            "penumbra2-qmdb-adv-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let _ = std::fs::remove_dir_all(&tmp);
        {
            let mut db = QmdbStore::open(&tmp).unwrap();
            db.put(b"k1".to_vec(), b"old_val".to_vec()).unwrap();
            let root_v1 = db.commit().unwrap();
            let old_proof = db.prove_inclusion(b"k1").unwrap();
            assert!(verify_qmdb_inclusion(&root_v1, b"k1", b"old_val", &old_proof));

            // Delete k1 -> new QMDB root clears bit 0 in ActiveBitmap!
            db.delete(b"k1".to_vec()).unwrap();
            let root_v2 = db.commit().unwrap();
            assert!(db.prove_inclusion(b"k1").is_none());
            // Replaying old proof against root_v2 MUST fail!
            assert!(!verify_qmdb_inclusion(&root_v2, b"k1", b"old_val", &old_proof));
            // Even updating peaks/leaf_count/bitmap_root to root_v2 with old bitmap_word MUST fail!
            let mut forged = old_proof.clone();
            forged.leaf_count = db.total_ops();
            assert!(!verify_qmdb_inclusion(&root_v2, b"k1", b"old_val", &forged));
        }
        let _ = std::fs::remove_dir_all(&tmp);

        // 4. FROST Custody: duplicate signer indices & unknown share indices MUST fail cleanly without panic!
        let zec_comm = ZcashFrostCommittee::run_dkg(0, 5, 7).unwrap();
        assert!(matches!(
            zec_comm.sign_withdrawal(&[1, 1, 1, 1, 1], b"dup-signers"),
            Err(CustodyError::InsufficientSigners { needed: 5, got: 1 })
        ));
        assert!(matches!(
            zec_comm.sign_withdrawal(&[1, 2, 3, 4, 999], b"unknown-share"),
            Err(CustodyError::InvalidAllocation(_))
        ));

        // 5. Nested Escrow: cross-room AND cross-chain DisputeVerdictCert replay MUST fail closed!
        let alloc = StakeWeightedAllocation::equal_weight(7, 5).unwrap();
        let room_a = blake3_hash(b"room", b"A");
        let room_b = blake3_hash(b"room", b"B");
        let zec_room_a = ZcashNestedEscrowRoom::open(room_a, alloc.clone()).unwrap();
        let zec_room_b = ZcashNestedEscrowRoom::open(room_b, alloc.clone()).unwrap();
        let btc_room_a = BitcoinNestedEscrowRoom::open(room_a, alloc).unwrap();
        let sighash = b"escrow-payout-sighash-32bytes!!!".to_vec();
        let claim_a = DisputeClaim {
            room_id: room_a,
            chain: CustodyChain::ZcashOrchard,
            winner_seat: SEAT_ALICE,
            pot_amount: 1_000_000,
            escrow_fee_bps: 100,
            transcript_hash: [0x11u8; 32],
            payout_sighash: sighash.clone(),
        };
        let d_a = claim_a.verdict_digest();
        let mut nodes = nodes;
        let sigs_a: Vec<(usize, ligerito_wots::consensus::NotarizeVote)> = (0..5)
            .map(|i| (i, nodes[i].sign_notarize_digest(0, &d_a)))
            .collect();
        let verdict_a = DisputeVerdictCert {
            claim: claim_a,
            view: 0,
            signatures: sigs_a,
        };
        // Replaying Room A's ZEC verdict on Room B MUST fail with RoomMismatch!
        assert!(matches!(
            zec_room_b.settle_dispute(&verdict_a, &ids, &[1, 2, 3, 4, 5], &sighash),
            Err(EscrowError::RoomMismatch)
        ));
        // Replaying Room A's ZEC verdict on Room A's BTC room MUST fail with ChainMismatch!
        assert!(matches!(
            btc_room_a.settle_dispute(&verdict_a, &ids, &[1, 2, 3, 4, 5], &sighash),
            Err(EscrowError::ChainMismatch)
        ));
        // Legitimate Room A ZEC settlement succeeds!
        assert!(zec_room_a
            .settle_dispute(&verdict_a, &ids, &[1, 2, 3, 4, 5], &sighash)
            .is_ok());

        // 6. Proxy Security Budget: dust-splitting sub-cent ZEC deposits MUST NOT bypass TVL cap!
        // Set tight cap: 10 bonded UM @ $0.45 = $4.50 -> 67% = $3.00 -> @1.5x = $2.00 max TVL (200 cents)
        let mut budget = EscrowSecurityBudget::default_devnet(10);
        assert_eq!(budget.max_escrow_tvl_usd_cents(), 200);
        // Each 20,000 zat deposit is ~$0.0084 (< $0.01). Previously truncated to 0 cents forever!
        let mut accepted = 0u32;
        for _ in 0..300 {
            if budget.check_and_record_mint(false, 20_000).is_ok() {
                accepted += 1;
            } else {
                break;
            }
        }
        assert!(
            accepted < 250,
            "sub-cent dust deposits MUST be capped by cumulative ceil TVL (accepted {accepted})"
        );

        // 7. Proxy: revoke-and-steal AND double-slashing MUST both fail closed!
        let mut preg = EscrowProxyRegistry::new();
        preg.register_validator_vault(0, [0xAAu8; 16], 100);
        preg.mint_operator_nft(
            0,
            EscrowProxyScope::OPERATOR_DEFAULT,
            ids[0].clone(),
            5,
            None,
            "op-0",
        )
        .unwrap();
        // Emergency revoke at epoch 5 MUST keep gen 1 slashable during unbonding window (<= epoch 6)!
        preg.revoke_operator_nft_at_epoch(0, 5).unwrap();
        let fault = EscrowSlashFault::FalseDepositAttestation {
            chain_tag: "zcash-orchard".into(),
            txid: "bad-tx".into(),
        };
        let r1 = preg.apply_escrow_slash(0, 1, 5, fault.clone()).unwrap();
        assert_eq!(r1.stake_slashed, 25);
        // Re-submitting the exact same (generation, fault) MUST fail with DuplicateSlash!
        assert!(matches!(
            preg.apply_escrow_slash(0, 1, 5, fault),
            Err(ProxyError::DuplicateSlash(0, 1))
        ));

        // 8. Watcher: exact decimal BTC parsing rejects negative/NaN/overflow and preserves 1-sat precision!
        assert_eq!(watcher::parse_btc_value_to_sats(&serde_json::json!(0.00000001)), Some(1));
        assert_eq!(watcher::parse_btc_value_to_sats(&serde_json::json!(20999999.99999999)), Some(2_099_999_999_999_999));
        assert_eq!(watcher::parse_btc_value_to_sats(&serde_json::json!(-0.5)), None);
        assert_eq!(watcher::parse_btc_value_to_sats(&serde_json::json!(25_000_000.0)), None);

        // 9. Launchpad: cannot sell tokens when circulating_supply == 0, and cannot vote with 0 power or post-exec!
        let mut lp = TokenLaunchpad::new();
        let tok = lp
            .launch_token(
                TokenLaunchParams {
                    name: "Edge Coin".into(),
                    symbol: "EDGE".into(),
                    quote_asset: "UM".into(),
                    total_supply: 10_000,
                    start_price_micro: 100,
                    end_price_micro: 500,
                    curve: CurveType::Linear,
                    num_positions: 10,
                    fee_bps: 100,
                    charter_mode: CharterMode::BondingCurve,
                    subscription_target_quote: None,
                    permanent_treasury_bps: None,
                },
                1_700_000_000_000,
            )
            .unwrap();
        // Even with an MM bid LP on the book, selling when circulating_supply == 0 MUST fail!
        lp.add_market_maker_lp(&tok.token_id, "mm".into(), 95, 0, 5_000_000)
            .unwrap();
        assert!(matches!(
            lp.execute_uniform_slot_batch(
                &tok.token_id,
                &[BatchOrder {
                    trader: "attacker".into(),
                    is_buy: false,
                    amount_in: 100,
                }],
                1
            ),
            Err(LaunchpadError::InsufficientLiquidity)
        ));

        // 10. Registry: obfuscated SVG XSS, fake PNG magic, and Cyrillic homoglyph ticker spoofing MUST fail!
        let mut oreg = OnChainRegistry::with_canonical_genesis("penumbra-1");
        for xss in [
            "<svg onclick=\"alert(1)\"></svg>",
            "<svg onLoad = \"alert(1)\"></svg>",
            "<svg><animate onbegin=alert(1) /></svg>",
            "<svg><a href=\"javascript:alert(1)\"></a></svg>",
            "<svg><use xlink:href=\"http://evil.com/x.svg#a\"/></svg>",
            "<!DOCTYPE svg [<!ENTITY xxe SYSTEM \"file:///etc/passwd\">]><svg></svg>",
        ] {
            assert!(
                matches!(
                    validate_and_hash_icon("image/svg+xml", xss.as_bytes()),
                    Err(RegistryError::UnsafeSvgIcon)
                ),
                "XSS payload MUST be rejected: {xss}"
            );
        }
        assert!(validate_and_hash_icon("image/png", b"<html><script>alert(1)</script></html>").is_err());
        // Cyrillic 'С' (\u{0421}) homoglyph spoofing "USDC" MUST be rejected!
        assert!(matches!(
            oreg.register_token_factory_asset(
                "t_spoof",
                "a_spoof",
                "U\u{0421}DC",
                "Fake USDC",
                "homoglyph",
                None,
                None,
                5
            ),
            Err(RegistryError::InvalidMetadata(_))
        ));
    }

    #[test]
    fn test_quantum_recoverable_zcash_and_bitcoin_67_of_100_vault_reshare_and_qday_recovery() {
        // Epoch 0: 7 validators with realistic PoS stakes = 100 total (67-of-100 threshold)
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
        let val_pq_root = blake3_hash(b"penumbra2-validator-pq-epoch-root", b"epoch-0");

        // 1. Initialize Quantum-Recoverable 67-of-100 vaults for BOTH Zcash Orchard & Bitcoin Taproot!
        let zec0 = ZcashFrostCommittee::run_quantum_recoverable_dkg(0, alloc0.clone()).unwrap();
        let btc0 =
            BitcoinTaprootCommittee::run_quantum_recoverable_dkg(0, alloc0, val_pq_root).unwrap();
        assert!(zec0.is_quantum_recoverable());
        assert!(btc0.is_quantum_recoverable());
        let zec_ak_e0 = zec0.group_key_bytes();
        let zec_qr_commit_e0 = zec0.qr_metadata.as_ref().unwrap().qr_commitment;
        let btc_spk_e0 = btc0.taproot_p2tr_script_pubkey_hex();
        let btc_leaf_e0 = btc0.pq_tapleaf.as_ref().unwrap().tapleaf_merkle_root;
        assert!(btc0.pq_tapleaf.as_ref().unwrap().verify_leaf_hash());
        // Verify canonical Orchard ỹ == 0 sign bit on ak!
        assert_eq!(zec_ak_e0[31] & 0x80, 0);

        // 2. Normal pre-Q-day withdrawals work identically (RedPallas & BIP-341 TapLeaf-tweaked key-path)!
        let zsig0 = zec0
            .sign_withdrawal_by_validators(&[0, 1, 2], b"pre-qday-pZEC-withdrawal")
            .unwrap();
        assert!(zsig0.verified);
        let bsig0 = btc0
            .sign_withdrawal_by_validators(&[0, 1, 2], b"pre-qday-pBTC-taproot-sighash32!")
            .unwrap();
        assert!(bsig0.verified);

        // 3. Epoch 1 stake shift (new validator #7 joins with 28% stake; #0 drops to 10%)!
        //    Dealerless reshare rotates BOTH FROST shares AND GF(2^32) PQ recovery shares WITHOUT reconstructing sk!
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
        let mut zec1 = zec0
            .reshare_stake_weighted(1, alloc1.clone(), &[0, 1, 2])
            .unwrap();
        let btc1 = btc0
            .reshare_stake_weighted(1, alloc1, &[0, 1, 2])
            .unwrap();

        // Exact same L1 addresses & PQ recovery commitments preserved across epoch reshare!
        assert_eq!(zec1.group_key_bytes(), zec_ak_e0);
        assert_eq!(zec1.qr_metadata.as_ref().unwrap().qr_commitment, zec_qr_commit_e0);
        assert_eq!(btc1.taproot_p2tr_script_pubkey_hex(), btc_spk_e0);
        assert_eq!(btc1.pq_tapleaf.as_ref().unwrap().tapleaf_merkle_root, btc_leaf_e0);

        // 4. Q-DAY RECOVERY: Minority/stale coalition [0, 1, 2] (42% stake in Epoch 1) MUST be rejected!
        let frozen_orchard_root = blake3_hash(b"zcash-frozen-orchard-root", b"qday-block");
        let frozen_btc_block = blake3_hash(b"btc-frozen-block", b"qday-block");
        assert!(matches!(
            zec1.execute_quantum_recovery_by_validators(
                &[0, 1, 2],
                frozen_orchard_root,
                "penumbra2_pq_vault_v2"
            ),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 42 })
        ));
        assert!(matches!(
            btc1.execute_quantum_recovery_by_validators(
                &[0, 1, 2],
                frozen_btc_block,
                "penumbra2_pq_vault_v2"
            ),
            Err(CustodyError::InsufficientSigners { needed: 67, got: 42 })
        ));

        // 5. Q-DAY RECOVERY: New Epoch-1 >=67% coalition [1, 2, 3, 7] (72% stake) recovers sk from
        //    reshared GF(2^32) shares, proves ak == [orchard_expand(sk)]*G, and emits verified Ligerito QROM-128 proof!
        let zec_qr_proof = zec1
            .execute_quantum_recovery_by_validators(
                &[1, 2, 3, 7],
                frozen_orchard_root,
                "penumbra2_pq_orchard_recovery_pool",
            )
            .unwrap();
        assert!(zec_qr_proof.verified);
        assert!(verify_quantum_recovery_hvzk(&zec_qr_proof).is_ok());

        let btc_qr_proof = btc1
            .execute_quantum_recovery_by_validators(
                &[1, 2, 3, 7],
                frozen_btc_block,
                "penumbra2_pq_taproot_recovery_pool",
            )
            .unwrap();
        assert!(btc_qr_proof.verified);
        assert!(verify_quantum_recovery_hvzk(&btc_qr_proof).is_ok());

        // 6. Adversarial checks:
        // (a) Redirecting destination_pq_addr MUST fail standalone Ligerito QROM-128 verification!
        let mut redirected = zec_qr_proof.clone();
        redirected.statement.destination_pq_addr = "penumbra2_attacker_address".into();
        assert!(verify_quantum_recovery_hvzk(&redirected).is_err());

        // (b) 1-bit flip in Ligerito QROM-128 HVZK proof MUST fail!
        let mut bad_proof = zec_qr_proof.clone();
        let mid = bad_proof.ligerito_hvzk_proof.len() / 2;
        bad_proof.ligerito_hvzk_proof[mid] ^= 1;
        assert!(verify_quantum_recovery_hvzk(&bad_proof).is_err());

        // (c) Corrupting 1 GF(2^32) recovery share MUST fail closed!
        let first_v1_share = zec1.allocation.validator_shares[&1][0];
        zec1.corrupt_qr_share_for_test(first_v1_share);
        assert!(matches!(
            zec1.execute_quantum_recovery_by_validators(
                &[1, 2, 3, 7],
                frozen_orchard_root,
                "penumbra2_pq_orchard_recovery_pool"
            ),
            Err(CustodyError::QuantumRecoveryFailed(_))
        ));

        // (d) Legacy non-QR FROST committee MUST fail with NotQuantumRecoverable!
        let legacy = ZcashFrostCommittee::run_dkg(0, 5, 7).unwrap();
        assert!(!legacy.is_quantum_recoverable());
        assert!(matches!(
            legacy.execute_quantum_recovery_by_validators(
                &[1, 2, 3, 4, 5],
                frozen_orchard_root,
                "penumbra2_pq"
            ),
            Err(CustodyError::NotQuantumRecoverable)
        ));
    }
}
