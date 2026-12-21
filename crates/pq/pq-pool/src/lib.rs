//! `penumbra-pq-pool`: the `penumbra-2` coexisting post-quantum shielded pool & DEX tx engine.

pub mod compute;
pub mod hub;
pub mod keys;
pub mod memo;
pub mod pool;
pub mod tree;
pub mod tx_circuit;
pub mod gadgets;
pub mod r1cs;
pub mod r1cs_proof;
pub mod vision;
mod vision_constants;
pub mod tx;
pub mod wallet;


pub use keys::{
    asset_id_from_denom, auction_nft_asset_id, blake3_hash, da_pin_receipt_asset_id,
    delegation_asset_id, derive_canonical_nullifier, derive_diversified_pk_d,
    derive_epoch_nullifier, derive_gov_vote_nullifier, escrow_nft_asset_id,
    loan_offer_nft_asset_id, lpnft_closed_asset_id, lpnft_opened_asset_id,
    lpnft_withdrawn_asset_id, margin_position_nft_asset_id, position_id_from_nonce,
    syndicate_token_hash, unbonding_asset_id, AssetId, Hash32, NoteCommitment, NoteWotsAuth,
    Nullifier, PqAddress, PqFullViewingKey, PqNote, PqSpendKey,
};
pub use compute::{ComputeChannel, ComputeError, ComputeMarket, ComputeProvider, ComputeSku, ModelRecord};
pub use memo::{
    DaMemoTier, MemoError, PqEncryptedMemo, MEMO_BUCKET_EXTENDED, MEMO_BUCKET_STANDARD,
};
pub use pool::{
    tx_contains_privileged_mint, DaPinRecord, DaPinRegistry, DutchAuctionRecord, GovTally,
    PendingFrostWithdrawal, PendingIbcV1Packet, PendingIbcV2Packet, PqShieldedPool,
    ShieldedEscrowRecord, ShieldedLoanOfferRecord, ShieldedMarginPositionRecord, TxApplyPolicy,
    VerifiedZkVmVerdict,
};
pub use tree::{
    merkle_root_slice, prove_epoch_non_membership, prove_sorted_inclusion,
    verify_epoch_non_membership, verify_sorted_inclusion, BatchSwapOutputAccumulator,
    BatchSwapOutputData, MerklePath, PqStateTree, SortedEpochInclusionProof,
    SortedEpochNonMembershipProof, TachyonNullifierAccumulator, MAX_TREE_LEAVES, TREE_DEPTH,
};
pub use tx::{
    verify_tx_independent, verify_tx_independent_with_min_profile, DaPinBucket, ExternalValueFlow,
    GovVoteWitness, PqPoolError, PqSwapBody, PqTransaction, PqTransactionBody, PqTransactionPlan,
    PqTxProver, SecurityProfile, SpendPlan, TxProveMetrics, TxVerifyMetrics,
    MAX_LIGERITO_PROOF_BYTES, MAX_TX_EXTERNAL_FLOWS, MAX_TX_OUTPUTS, MAX_TX_SPENDS, MAX_TX_SWAPS,
};
pub use wallet::{hex_decode_32, PqWalletFile, TrackedNote};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_pool_migrate_spend_swap_frost_burn_and_tachyon_prune() {
        let um = asset_id_from_denom("upenumbra");
        let pzec = asset_id_from_denom("pZEC");
        let alice = PqSpendKey::from_seed([0x11u8; 32]);
        let bob = PqSpendKey::from_seed([0x22u8; 32]);

        let mut pool = PqShieldedPool::new();
        pool.set_turnstile_cap(um, 1_000_000);
        let prover = PqTxProver::new();

        // 1. PoolMigrate: migrate 500 UM from penumbra-1 into penumbra-2 + mint 200 pZEC via FROST bridge
        let alice_um_note = PqNote::new(um, 500, alice.address(0), [0xA1u8; 32]);
        let alice_zec_note = PqNote::new(pzec, 200, alice.address(1), [0xA2u8; 32]);
        let migrate_plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![],
            outputs: vec![alice_um_note.clone(), alice_zec_note.clone()],
            swaps: vec![],
            external_flows: vec![
                ExternalValueFlow::PoolMigrateIn {
                    asset_id: um,
                    amount: 500,
                    penumbra1_nullifier: [0x99u8; 32],
                },
                ExternalValueFlow::FrostBridgeMint {
                    chain_tag: "zcash-orchard".into(),
                    asset_id: pzec,
                    amount: 200,
                    source_txid: [0x77u8; 32],
                },
            ],
        };
        let (tx1, _) = prover.prove_tx(&migrate_plan, &pool.state_tree, &alice).unwrap();
        let v1 = pool.apply_tx_with_policy(&tx1, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(v1.ligerito_ok && v1.wots_ok && v1.balance_ok);
        assert_eq!(pool.state_tree.len(), 2);

        // 2. Unified shielded tx: spend both notes -> pay Bob 300 UM, swap 190 UM -> pZEC, fee 10 UM,
        //    and burn 150 pZEC for Zcash Orchard FROST withdrawal + 50 pZEC change!
        let spend_plan = PqTransactionPlan {
            epoch: 0,
            spends: vec![
                SpendPlan { note: alice_um_note, position: 0 },
                SpendPlan { note: alice_zec_note, position: 1 },
            ],
            outputs: vec![
                PqNote::new(um, 300, bob.address(0), [0xB1u8; 32]),
                PqNote::new(pzec, 50, alice.address(2), [0xA3u8; 32]),
            ],
            swaps: vec![PqSwapBody {
                asset_1: um,
                asset_2: pzec,
                delta_1_i: 190,
                delta_2_i: 0,
                swap_commitment: [0x55u8; 32],
            }],
            external_flows: vec![
                ExternalValueFlow::Fee { asset_id: um, amount: 10 },
                ExternalValueFlow::FrostBridgeBurn {
                    chain_tag: "zcash-orchard".into(),
                    asset_id: pzec,
                    amount: 150,
                    destination_addr_hash: [0x44u8; 32],
                },
            ],
        };
        let (tx2, m2) = prover.prove_tx(&spend_plan, &pool.state_tree, &alice).unwrap();
        assert_eq!(tx2.spend_auths.len(), 2);
        // Each note has its own unique 16-byte WOTS+C public key (zero cross-note linkability!)
        assert_ne!(tx2.spend_auths[0].pk, tx2.spend_auths[1].pk);
        assert_eq!(m2.wots_bytes, 2 * (272 + 16 + 24));

        // 3. Adversarial tamper checks before applying:
        // (a) 1-bit flip in Ligerito HVZK proof bytes MUST fail
        let mut bad_proof_tx = tx2.clone();
        let mid = bad_proof_tx.proof.pcs.len() / 2;
        bad_proof_tx.proof.pcs[mid] ^= 1;
        assert!(verify_tx_independent(&bad_proof_tx, &pool.valid_anchors, |_| false).is_err());

        // (b) 1-bit flip in WOTS+C signature MUST fail
        let mut bad_wots_tx = tx2.clone();
        bad_wots_tx.spend_auths[0].sig_bytes[13] ^= 1;
        assert!(verify_tx_independent(&bad_wots_tx, &pool.valid_anchors, |_| false).is_err());

        // (c) Redirecting FROST withdrawal destination in mempool MUST fail
        let mut redirected_tx = tx2.clone();
        if let ExternalValueFlow::FrostBridgeBurn { destination_addr_hash, .. } =
            &mut redirected_tx.body.external_flows[1]
        {
            destination_addr_hash[0] ^= 1;
        }
        assert!(verify_tx_independent(&redirected_tx, &pool.valid_anchors, |_| false).is_err());

        // (c2) 1-bit flip in R1CS GF(2^128) Zero-Check Sumcheck MUST fail!
        let mut bad_r1cs_tx = tx2.clone();
        bad_r1cs_tx.proof.rounds[0][1] ^= 1;
        assert!(matches!(
            verify_tx_independent(&bad_r1cs_tx, &pool.valid_anchors, |_| false),
            Err(PqPoolError::ConstraintUnsatisfied(_))
        ));
        assert!(m2.r1cs_constraints >= 1_200);

        // (d) Honest tx applies cleanly, queues FROST withdrawal, and blocks double-spend!
        pool.apply_tx_with_policy(&tx2, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.pending_frost_withdrawals.len(), 1);
        assert_eq!(pool.pending_frost_withdrawals[0].amount, 150);
        assert!(pool.apply_tx_with_policy(&tx2, crate::pool::TxApplyPolicy::test_fixtures()).is_err()); // double-spend rejected!

        // 4. A valid proof of a different transaction cannot be substituted.
        let mut swapped = tx2.clone();
        swapped.proof = tx1.proof.clone();
        assert!(verify_tx_independent(&swapped, &pool.valid_anchors, |_| false).is_err());

        // 5. Tachyon epoch pruning: active nullifiers drop to 0 while accumulator root advances!
        assert_eq!(pool.nullifiers.active_len(), 2);
        let root_before = pool.nullifiers.historical_accumulator_root;
        let (sealed_epoch, _ep_root, pruned, da_nfs) = pool.advance_epoch();
        assert_eq!(sealed_epoch, 0);
        assert_eq!(pruned, 2);
        assert_eq!(da_nfs.len(), 2);
        assert_eq!(pool.nullifiers.active_len(), 0);
        assert_ne!(pool.nullifiers.historical_accumulator_root, root_before);
    }

    #[test]
    fn test_adversarial_pq_pool_replay_turnstile_epoch_merkle_and_hex() {
        let um = asset_id_from_denom("upenumbra");
        let pzec = asset_id_from_denom("pZEC");
        let alice = PqSpendKey::from_seed([0x33u8; 32]);
        let prover = PqTxProver::new();

        // 1. CVE-2012-2459 second-preimage resistance: [A, B, C] != [A, B, C, C]
        let a = blake3_hash(b"t", b"a");
        let b = blake3_hash(b"t", b"b");
        let c = blake3_hash(b"t", b"c");
        assert_ne!(
            merkle_root_slice(&[a, b, c], b"empty"),
            merkle_root_slice(&[a, b, c, c], b"empty"),
            "odd-leaf Merkle root MUST NOT collide with duplicated-tail root"
        );

        // 2. MerklePath position malleability (position + 2^24) MUST fail closed!
        let mut tree = PqStateTree::new();
        let pos0 = tree.insert(a);
        let mut forged_path = tree.witness(pos0).unwrap();
        assert!(forged_path.verify(&a, &tree.root()));
        forged_path.position = MAX_TREE_LEAVES; // bit 24 set -> low 24 bits == 0!
        assert!(
            !forged_path.verify(&a, &tree.root()),
            "position >= 2^TREE_DEPTH MUST be rejected"
        );

        // 3. Non-ASCII 64-byte string MUST NOT panic hex_decode_32!
        let utf8_64 = format!("{}a", "€".repeat(21)); // 21 * 3 + 1 = 64 bytes
        assert_eq!(utf8_64.len(), 64);
        assert!(hex_decode_32(&utf8_64).is_err());

        // 4. FrostBridgeMint replay protection (both cross-tx AND within-tx)!
        let mut pool = PqShieldedPool::new();
        pool.set_turnstile_cap(um, 1_000);
        let (frost_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(pzec, 500, alice.address(0), [1u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::FrostBridgeMint {
                        chain_tag: "zcash-orchard".into(),
                        asset_id: pzec,
                        amount: 500,
                        source_txid: [0xABu8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&frost_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&frost_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::DuplicateBridgeDeposit)
        ));

        // 5. Within-tx split-flow turnstile cap bypass (600 + 600 > 1000 cap) MUST fail closed!
        let (cap_bypass_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 1_200, alice.address(1), [2u8; 32])],
                    swaps: vec![],
                    external_flows: vec![
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: um,
                            amount: 600,
                            penumbra1_nullifier: [0x01u8; 32],
                        },
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: um,
                            amount: 600,
                            penumbra1_nullifier: [0x02u8; 32],
                        },
                    ],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&cap_bypass_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::TurnstileCapExceeded)
        ));
        assert_eq!(pool.turnstile_migrated.get(&um).copied().unwrap_or(0), 0);

        // 6. Within-tx duplicate PoolMigrateIn nullifier MUST fail closed!
        let (dup_p1_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 200, alice.address(2), [3u8; 32])],
                    swaps: vec![],
                    external_flows: vec![
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: um,
                            amount: 100,
                            penumbra1_nullifier: [0x09u8; 32],
                        },
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: um,
                            amount: 100,
                            penumbra1_nullifier: [0x09u8; 32],
                        },
                    ],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&dup_p1_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::NullifierAlreadySpent)
        ));

        // 7. Post-Tachyon-prune stale-epoch tx replay MUST fail with InvalidEpoch!
        let note0 = PqNote::new(um, 400, alice.address(3), [4u8; 32]);
        let (mig_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![note0.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 400,
                        penumbra1_nullifier: [0x10u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&mig_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        let (spend_ep0, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: note0, position: 1 }],
                    outputs: vec![PqNote::new(um, 400, alice.address(4), [5u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&spend_ep0, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        // Advance epoch -> prunes epoch 0 active nullifiers!
        pool.advance_epoch();
        assert_eq!(pool.nullifiers.active_len(), 0);
        // Replaying spend_ep0 MUST be rejected with InvalidEpoch (not silently accepted!)
        assert!(matches!(
            pool.apply_tx_with_policy(&spend_ep0, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::InvalidEpoch { expected: 1, got: 0 })
        ));

        // 8. Zero-amount bridge flow & invalid self-swap MUST be rejected!
        assert!(matches!(
            prover.prove_tx(
                &PqTransactionPlan {
                    epoch: 1,
                    spends: vec![],
                    outputs: vec![],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::FrostBridgeMint {
                        chain_tag: "zcash-orchard".into(),
                        asset_id: pzec,
                        amount: 0,
                        source_txid: [0xFFu8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            ),
            Err(PqPoolError::ZeroAmountFlow)
        ));
        assert!(matches!(
            prover.prove_tx(
                &PqTransactionPlan {
                    epoch: 1,
                    spends: vec![],
                    outputs: vec![],
                    swaps: vec![PqSwapBody {
                        asset_1: um,
                        asset_2: um,
                        delta_1_i: 0,
                        delta_2_i: 0,
                        swap_commitment: [0u8; 32],
                    }],
                    external_flows: vec![],
                },
                &pool.state_tree,
                &alice,
            ),
            Err(PqPoolError::InvalidSwap)
        ));
    }

    #[test]
    fn test_all_classical_penumbra_actions_in_ligerito() {
        let um = asset_id_from_denom("upenumbra");
        let usdc = asset_id_from_denom("USDC");
        let validator = blake3_hash(b"test-val", b"rotko-val-0");
        let del_asset = delegation_asset_id(&validator);
        let unb_asset = unbonding_asset_id(&validator, 0);

        let alice = PqSpendKey::from_seed([0x42u8; 32]);
        let mut pool = PqShieldedPool::new();
        let prover = PqTxProver::new();

        // 1. Seed Alice with 10_000 UM
        let um_note = PqNote::new(um, 10_000, alice.address(0), [1u8; 32]);
        let (seed_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![um_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 10_000,
                        penumbra1_nullifier: [0x10u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&seed_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // 2. StakeDelegate: 4_000 UM -> 4_000 udelegation_<val> + 6_000 UM change
        let del_note = PqNote::new(del_asset, 4_000, alice.address(0), [2u8; 32]);
        let um_change = PqNote::new(um, 6_000, alice.address(0), [3u8; 32]);
        let (del_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: um_note,
                        position: 0,
                    }],
                    outputs: vec![del_note.clone(), um_change.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeDelegate {
                        validator_id: validator,
                        um_asset_id: um,
                        delegation_asset_id: del_asset,
                        unbonded_amount: 4_000,
                        delegation_amount: 4_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&del_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.delegated_by_validator.get(&validator).copied(), Some(4_000));

        // 3. GovernanceDelegatorVote: vote YES on proposal #7 WITHOUT spending del_note!
        let del_pos = 1u64;
        let del_path = pool.state_tree.witness(del_pos).unwrap();
        let vote_nf = alice.derive_gov_vote_nullifier(7, &del_note.commitment());
        let gv_witness = GovVoteWitness {
            proposal_id: 7,
            vote_choice: 1, // Yes
            validator_id: validator,
            delegation_note: del_note.clone(),
            path: del_path,
        };
        let (vote_tx, _) = prover
            .prove_tx_with_votes(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::GovernanceDelegatorVote {
                        proposal_id: 7,
                        vote_choice: 1,
                        validator_id: validator,
                        voting_power: 4_000,
                        vote_nullifier: vote_nf,
                    }],
                },
                pool.state_tree.root(),
                &[],
                &[gv_witness],
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&vote_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.gov_tallies.get(&7).unwrap().yes, 4_000);
        // Double-vote on proposal #7 MUST fail closed!
        assert!(matches!(
            pool.apply_tx_with_policy(&vote_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::NullifierAlreadySpent)
        ));

        // 4. StakeUndelegate -> StakeUndelegateClaim (with 5% = 500 bps slashing penalty -> 3_800 UM!)
        let unb_note = PqNote::new(unb_asset, 4_000, alice.address(0), [4u8; 32]);
        let (undel_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: del_note,
                        position: del_pos,
                    }],
                    outputs: vec![unb_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegate {
                        validator_id: validator,
                        delegation_asset_id: del_asset,
                        unbonding_asset_id: unb_asset,
                        delegation_amount: 4_000,
                        unbonding_amount: 4_000,
                        start_epoch: 0,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&undel_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.delegated_by_validator.get(&validator).copied(), Some(0));

        let unb_pos = pool.state_tree.len() - 1;
        // Slashing fraud attempt (trying to claim 4_000 instead of 3_800 under 500 bps penalty) MUST fail!
        assert!(matches!(
            prover.prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: unb_note.clone(),
                        position: unb_pos,
                    }],
                    outputs: vec![PqNote::new(um, 4_000, alice.address(0), [5u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegateClaim {
                        validator_id: validator,
                        unbonding_asset_id: unb_asset,
                        um_asset_id: um,
                        unbonding_amount: 4_000,
                        penalty_bps: 500,
                        claimed_um: 4_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            ),
            Err(PqPoolError::BalanceMismatch)
        ));

        let claimed_um_note = PqNote::new(um, 3_800, alice.address(0), [6u8; 32]);
        let (claim_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: unb_note,
                        position: unb_pos,
                    }],
                    outputs: vec![claimed_um_note],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegateClaim {
                        validator_id: validator,
                        unbonding_asset_id: unb_asset,
                        um_asset_id: um,
                        unbonding_amount: 4_000,
                        penalty_bps: 500,
                        claimed_um: 3_800,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&claim_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // 5. DexSwapClaim: claim 1_250 USDC batch output & verify replay protection!
        let swap_cm = blake3_hash(b"swap-cm", b"swap-1");
        let usdc_out = PqNote::new(usdc, 1_250, alice.address(0), [7u8; 32]);
        let (swap_claim_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![usdc_out],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DexSwapClaim {
                        swap_commitment: swap_cm,
                        asset_1: um,
                        asset_2: usdc,
                        lambda_1_i: 0,
                        lambda_2_i: 1_250,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&swap_claim_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&swap_claim_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::NullifierAlreadySpent)
        ));

        // 6. DexPositionClose + DexPositionWithdraw via upgraded LP NFT!
        let pos_id = position_id_from_nonce(&[0x99u8; 32]);
        let lp_open_id = lpnft_opened_asset_id(&pos_id);
        let lp_closed_id = lpnft_closed_asset_id(&pos_id);
        let lp_wd_id = lpnft_withdrawn_asset_id(&pos_id);
        let lp_open_note = PqNote::new(lp_open_id, 1, alice.address(0), [8u8; 32]);
        let (mig_lp_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![lp_open_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: lp_open_id,
                        amount: 1,
                        penumbra1_nullifier: [0x98u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&mig_lp_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        let lp_open_pos = pool.state_tree.len() - 1;

        let lp_closed_note = PqNote::new(lp_closed_id, 1, alice.address(0), [9u8; 32]);
        let (close_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: lp_open_note,
                        position: lp_open_pos,
                    }],
                    outputs: vec![lp_closed_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DexPositionClose {
                        position_id: pos_id,
                        opened_lpnft_id: lp_open_id,
                        closed_lpnft_id: lp_closed_id,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&close_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        let lp_closed_pos = pool.state_tree.len() - 1;

        let lp_wd_note = PqNote::new(lp_wd_id, 1, alice.address(0), [10u8; 32]);
        let um_res = PqNote::new(um, 500, alice.address(0), [11u8; 32]);
        let usdc_res = PqNote::new(usdc, 250, alice.address(0), [12u8; 32]);
        let (wd_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: lp_closed_note,
                        position: lp_closed_pos,
                    }],
                    outputs: vec![lp_wd_note, um_res, usdc_res],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DexPositionWithdraw {
                        position_id: pos_id,
                        closed_lpnft_id: lp_closed_id,
                        withdrawn_lpnft_id: lp_wd_id,
                        asset_1: um,
                        asset_2: usdc,
                        r1: 500,
                        r2: 250,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&wd_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // 7. DutchAuctionSchedule + DutchAuctionWithdraw!
        let auction_id = blake3_hash(b"auction", b"dutch-1");
        let auc_nft_id = auction_nft_asset_id(&auction_id);
        let auc_nft_note = PqNote::new(auc_nft_id, 1, alice.address(0), [13u8; 32]);
        let um_after_auc = PqNote::new(um, 5_000, alice.address(0), [14u8; 32]);
        let (auc_sched_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: um_change,
                        position: 2,
                    }],
                    outputs: vec![auc_nft_note.clone(), um_after_auc],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DutchAuctionSchedule {
                        auction_id,
                        input_asset: um,
                        output_asset: usdc,
                        input_amount: 1_000,
                        min_output: 400,
                        max_output: 600,
                        start_height: 100,
                        end_height: 200,
                        auction_nft_id: auc_nft_id,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&auc_sched_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(pool.active_auctions.contains_key(&auction_id));
        let auc_pos = pool.state_tree.len() - 2;

        let (auc_wd_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: auc_nft_note,
                        position: auc_pos,
                    }],
                    outputs: vec![PqNote::new(usdc, 520, alice.address(0), [15u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DutchAuctionWithdraw {
                        auction_id,
                        auction_nft_id: auc_nft_id,
                        output_asset: usdc,
                        output_amount: 520,
                        refunded_input_asset: um,
                        refunded_input_amount: 0,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&auc_wd_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(!pool.active_auctions.contains_key(&auction_id));
        assert!(pool.withdrawn_auctions.contains(&auction_id));
    }

    #[test]
    fn test_ibc_v1_in_pq_pool_and_legacy_freeze() {
        let usdc = asset_id_from_denom("transfer/channel-2/uusdc");
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x66u8; 32]);
        let mut pool = PqShieldedPool::new();
        let prover = PqTxProver::new();

        // 1. Freeze legacy penumbra-1 Groth16 migration via rapid governance switch
        pool.set_legacy_v1_frozen(true);
        let (blocked_mig, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 1_000, alice.address(0), [1u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 1_000,
                        penumbra1_nullifier: [0x11u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&blocked_mig, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::LegacyPoolFrozen)
        ));

        // 2. Inbound ICS-20 IBC v1 deposit from Osmosis/Noble works EVEN WHILE legacy v1 is frozen!
        let usdc_note = PqNote::new(usdc, 5_000_000, alice.address(0), [2u8; 32]);
        let (ibc_in_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![usdc_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1Mint {
                        channel_id: "channel-2".into(),
                        packet_seq: 42,
                        denom: "transfer/channel-2/uusdc".into(),
                        asset_id: usdc,
                        amount: 5_000_000,
                        sender: "noble1senderxyz".into(),
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&ibc_in_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        // Replay of (channel-2, seq 42) must fail
        assert!(matches!(
            pool.apply_tx_with_policy(&ibc_in_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::DuplicateIbcPacket)
        ));

        // 3. Outbound ICS-20 IBC v1 withdrawal directly from PQ note (2 USDC out + 3 USDC change)
        let change_note = PqNote::new(usdc, 3_000_000, alice.address(0), [3u8; 32]);
        let (ibc_out_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: usdc_note,
                        position: 0,
                    }],
                    outputs: vec![change_note],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1Withdrawal {
                        channel_id: "channel-2".into(),
                        denom: "transfer/channel-2/uusdc".into(),
                        asset_id: usdc,
                        amount: 2_000_000,
                        destination_address: "osmo1receiverxyz".into(),
                        return_address: alice.address(0).to_penumbra2_string(),
                        timeout_revision_number: 1,
                        timeout_height: 99_999,
                        timeout_timestamp: 1_900_000_000_000_000_000,
                        memo: String::new(),
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&ibc_out_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.pending_ibcv1_packets.len(), 1);
        assert_eq!(pool.pending_ibcv1_packets[0].sequence, 1);
        assert_eq!(pool.pending_ibcv1_packets[0].channel_id, "channel-2");

        // 4. Timeout refund re-mints straight into PQ wallet & rejects double refund
        let refund_note = PqNote::new(usdc, 2_000_000, alice.address(0), [4u8; 32]);
        let (refund_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![refund_note],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1TimeoutRefund {
                        channel_id: "channel-2".into(),
                        packet_seq: 1,
                        asset_id: usdc,
                        amount: 2_000_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&refund_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(pool.pending_ibcv1_packets.is_empty());
        assert!(matches!(
            pool.apply_tx_with_policy(&refund_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::DuplicateIbcPacket)
        ));

        // 5. Turnstile velocity circuit breaker auto-pauses when >10% of cap tries to migrate in 1 epoch
        pool.set_legacy_v1_frozen(false);
        pool.set_turnstile_cap(um, 10_000);
        pool.set_turnstile_window_bps(1_000); // 10% = 1,000 max per epoch
        let (spike_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 1_500, alice.address(0), [5u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 1_500,
                        penumbra1_nullifier: [0x22u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&spike_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::TurnstileBreakerTripped)
        ));
        // Atomic rejection: a rejected tx must NOT trip the breaker!
        assert!(!pool.turnstile_breaker_tripped);
        // Accepting cumulative migrations hitting the 10% window (1,000) DOES trip the breaker!
        let (ok_window_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 1_000, alice.address(0), [6u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 1_000,
                        penumbra1_nullifier: [0x33u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        pool.apply_tx_with_policy(&ok_window_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(pool.turnstile_breaker_tripped);
        let (small_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 100, alice.address(0), [7u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 100,
                        penumbra1_nullifier: [0x44u8; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&small_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::TurnstileBreakerTripped)
        ));
        pool.reset_turnstile_breaker();
        pool.apply_tx_with_policy(&small_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // 6. Cross-epoch double-spend regression (P0-3): spending a note in epoch 0 then advancing
        // to epoch 1 MUST reject re-spending that exact same note in epoch 1!
        let spent_note = PqNote::new(usdc, 5_000_000, alice.address(0), [2u8; 32]);
        pool.advance_epoch();
        let (cross_epoch_double_spend, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 1,
                    spends: vec![SpendPlan {
                        note: spent_note,
                        position: 0,
                    }],
                    outputs: vec![PqNote::new(usdc, 5_000_000, alice.address(0), [8u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&cross_epoch_double_spend, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::NullifierAlreadySpent)
        ));

        // 7. IBC denom/asset_id confusion exploit regression (P0-2): burning junk asset while
        // declaring USDC denom MUST be rejected!
        let junk = asset_id_from_denom("junk_token");
        let bad_ibc_res = prover.prove_tx(
            &PqTransactionPlan {
                epoch: 1,
                spends: vec![],
                outputs: vec![PqNote::new(junk, 100, alice.address(0), [9u8; 32])],
                swaps: vec![],
                external_flows: vec![ExternalValueFlow::IbcV1Mint {
                    channel_id: "channel-2".into(),
                    packet_seq: 999,
                    denom: "transfer/channel-2/uusdc".into(),
                    asset_id: junk,
                    amount: 100,
                    sender: "attacker".into(),
                }],
            },
            &pool.state_tree,
            &alice,
        );
        assert!(matches!(bad_ibc_res, Err(PqPoolError::InvalidIbcFlow)));
    }

    #[test]
    fn test_real_shielded_lending_margin_and_syndicate_solvency() {
        let usdc = asset_id_from_denom("USDC");
        let voc_share = asset_id_from_denom("VOC");
        let lender = PqSpendKey::from_seed([0x31u8; 32]);
        let borrower = PqSpendKey::from_seed([0x32u8; 32]);
        let mut pool = PqShieldedPool::new();
        let prover = PqTxProver::new();

        // Mint 200 USDC to lender, 100 USDC to borrower
        let lender_usdc = PqNote::new(usdc, 200_000_000, lender.address(0), [1u8; 32]);
        let borrower_usdc = PqNote::new(usdc, 100_000_000, borrower.address(0), [2u8; 32]);
        let (seed_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![lender_usdc.clone(), borrower_usdc.clone()],
                    swaps: vec![],
                    external_flows: vec![
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: usdc,
                            amount: 200_000_000,
                            penumbra1_nullifier: [0xA1u8; 32],
                        },
                        ExternalValueFlow::PoolMigrateIn {
                            asset_id: usdc,
                            amount: 100_000_000,
                            penumbra1_nullifier: [0xA2u8; 32],
                        },
                    ],
                },
                &pool.state_tree,
                &lender,
            )
            .unwrap();
        pool.apply_tx_with_policy(&seed_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();

        // 1. Lender locks 100 USDC into real LoanOfferOpen -> receives LoanOfferNFT + 100 USDC change
        let offer_id = [0x44u8; 32];
        let offer_nft_id = loan_offer_nft_asset_id(&offer_id);
        let offer_nft = PqNote::new(offer_nft_id, 1, lender.address(0), [3u8; 32]);
        let lender_change = PqNote::new(usdc, 100_000_000, lender.address(0), [4u8; 32]);
        let (open_offer_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: lender_usdc,
                        position: 0,
                    }],
                    outputs: vec![offer_nft.clone(), lender_change],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::LoanOfferOpen {
                        offer_id,
                        asset_id: usdc,
                        amount: 100_000_000,
                        apr_bps: 650,
                        max_leverage_bps: 40_000,
                        loan_offer_nft_id: offer_nft_id,
                    }],
                },
                &pool.state_tree,
                &lender,
            )
            .unwrap();
        pool.apply_tx_with_policy(&open_offer_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.active_loan_offers[&offer_id].available(), 100_000_000);

        // 2. Borrower locks 25 USDC collateral + borrows 75 USDC from offer_id -> receives MarginPosNFT
        let pos_id = [0x55u8; 32];
        let pos_nft_id = margin_position_nft_asset_id(&pos_id);
        let pos_nft = PqNote::new(pos_nft_id, 1, borrower.address(0), [5u8; 32]);
        let borrower_change = PqNote::new(usdc, 75_000_000, borrower.address(0), [6u8; 32]);
        let (open_margin_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: borrower_usdc,
                        position: 1,
                    }],
                    outputs: vec![pos_nft.clone(), borrower_change.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::MarginPositionOpen {
                        position_id: pos_id,
                        offer_id,
                        collateral_asset_id: usdc,
                        collateral_amount: 25_000_000,
                        borrow_asset_id: usdc,
                        borrow_amount: 75_000_000,
                        position_nft_id: pos_nft_id,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap();
        pool.apply_tx_with_policy(&open_margin_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.active_loan_offers[&offer_id].available(), 25_000_000);

        // 3. Lender CANNOT cancel offer while 75 USDC is actively borrowed!
        let (bad_cancel_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: offer_nft.clone(),
                        position: 2,
                    }],
                    outputs: vec![PqNote::new(usdc, 100_000_000, lender.address(0), [7u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::LoanOfferCancel {
                        offer_id,
                        loan_offer_nft_id: offer_nft_id,
                        asset_id: usdc,
                        refund_amount: 100_000_000,
                    }],
                },
                &pool.state_tree,
                &lender,
            )
            .unwrap();
        assert!(pool.apply_tx_with_policy(&bad_cancel_tx, crate::pool::TxApplyPolicy::test_fixtures()).is_err());

        // 4. Borrower closes position (cannot mint > 25 USDC collateral; closing at 25 USDC succeeds)
        let (close_margin_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: pos_nft,
                        position: 4,
                    }],
                    outputs: vec![PqNote::new(usdc, 25_000_000, borrower.address(0), [8u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::MarginPositionClose {
                        position_id: pos_id,
                        position_nft_id: pos_nft_id,
                        payout_asset_id: usdc,
                        payout_amount: 25_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap();
        pool.apply_tx_with_policy(&close_margin_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.active_loan_offers[&offer_id].available(), 100_000_000);

        // Now lender CAN cancel and reclaim 100 USDC cleanly!
        let (ok_cancel_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: offer_nft,
                        position: 2,
                    }],
                    outputs: vec![PqNote::new(usdc, 100_000_000, lender.address(0), [9u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::LoanOfferCancel {
                        offer_id,
                        loan_offer_nft_id: offer_nft_id,
                        asset_id: usdc,
                        refund_amount: 100_000_000,
                    }],
                },
                &pool.state_tree,
                &lender,
            )
            .unwrap();
        pool.apply_tx_with_policy(&ok_cancel_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert!(pool.cancelled_loan_offers.contains(&offer_id));

        // 5. Real SyndicateSubscribe: borrower spends 50 USDC into $VOC keyless treasury & receives 50,000 VOC shares!
        let voc_hash = syndicate_token_hash("voc_1602");
        let voc_note = PqNote::new(voc_share, 50_000_000_000, borrower.address(0), [10u8; 32]);
        let rem_usdc = PqNote::new(usdc, 25_000_000, borrower.address(0), [11u8; 32]);
        let (sub_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: borrower_change,
                        position: 5,
                    }],
                    outputs: vec![voc_note.clone(), rem_usdc],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateSubscribe {
                        token_id_hash: voc_hash,
                        quote_asset_id: usdc,
                        quote_amount: 50_000_000,
                        share_asset_id: voc_share,
                        share_amount: 50_000_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap();
        pool.apply_tx_with_policy(&sub_tx, crate::pool::TxApplyPolicy::test_fixtures()).unwrap();
        assert_eq!(pool.syndicate_treasuries[&(voc_hash, usdc)], 50_000_000);
        assert_eq!(pool.syndicate_shares_minted[&voc_hash], 50_000_000_000);

        // Over-redemption (51 USDC > 50 USDC treasury) MUST fail!
        let (over_redeem_tx, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: voc_note.clone(),
                        position: 8,
                    }],
                    outputs: vec![PqNote::new(usdc, 51_000_000, borrower.address(0), [12u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateRedeem {
                        token_id_hash: voc_hash,
                        share_asset_id: voc_share,
                        share_amount: 50_000_000_000,
                        quote_asset_id: usdc,
                        quote_amount: 51_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap();
        assert!(matches!(
            pool.apply_tx_with_policy(&over_redeem_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::BalanceMismatch)
        ));

        // 1-share drain (burning 1 share to drain 50 USDC treasury) MUST fail with BalanceMismatch!
        let one_share_drain = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: voc_note.clone(),
                        position: 8,
                    }],
                    outputs: vec![
                        PqNote::new(voc_share, 49_999_999_999, borrower.address(0), [13u8; 32]),
                        PqNote::new(usdc, 50_000_000, borrower.address(0), [14u8; 32]),
                    ],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateRedeem {
                        token_id_hash: voc_hash,
                        share_asset_id: voc_share,
                        share_amount: 1,
                        quote_asset_id: usdc,
                        quote_amount: 50_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&one_share_drain, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::BalanceMismatch)
        ));

        // Sub-NAV SyndicateSubscribe (1 USDC for 50,000 shares on 50 USDC / 50,000 shares pool) MUST fail!
        let sub_nav_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: PqNote::new(usdc, 25_000_000, borrower.address(0), [11u8; 32]),
                        position: 9,
                    }],
                    outputs: vec![
                        PqNote::new(voc_share, 50_000_000_000, borrower.address(0), [15u8; 32]),
                        PqNote::new(usdc, 24_000_000, borrower.address(0), [16u8; 32]),
                    ],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateSubscribe {
                        token_id_hash: voc_hash,
                        quote_asset_id: usdc,
                        quote_amount: 1_000_000,
                        share_asset_id: voc_share,
                        share_amount: 50_000_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&sub_nav_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::BalanceMismatch)
        ));

        // Junk-asset SyndicateSubscribe against existing treasury MUST fail!
        let junk = asset_id_from_denom("junkcoin");
        let junk_note = PqNote::new(junk, 100, borrower.address(0), [17u8; 32]);
        let junk_pos = pool.insert_bridge_note_commitment(junk_note.commitment()).unwrap();
        let junk_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: junk_note,
                        position: junk_pos,
                    }],
                    outputs: vec![PqNote::new(voc_share, 1, borrower.address(0), [18u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateSubscribe {
                        token_id_hash: voc_hash,
                        quote_asset_id: junk,
                        quote_amount: 100,
                        share_asset_id: voc_share,
                        share_amount: 1,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&junk_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::BalanceMismatch)
        ));

        // Exact pro-rata SyndicateRedeem (half shares -> half treasury) MUST succeed!
        let half_redeem_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: voc_note,
                        position: 8,
                    }],
                    outputs: vec![
                        PqNote::new(voc_share, 25_000_000_000, borrower.address(0), [19u8; 32]),
                        PqNote::new(usdc, 25_000_000, borrower.address(0), [20u8; 32]),
                    ],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::SyndicateRedeem {
                        token_id_hash: voc_hash,
                        share_asset_id: voc_share,
                        share_amount: 25_000_000_000,
                        quote_asset_id: usdc,
                        quote_amount: 25_000_000,
                    }],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap()
            .0;
        pool.apply_tx_with_policy(&half_redeem_tx, crate::pool::TxApplyPolicy::test_fixtures())
            .unwrap();
        assert_eq!(pool.syndicate_treasuries[&(voc_hash, usdc)], 25_000_000);
        assert_eq!(pool.syndicate_shares_minted[&voc_hash], 25_000_000_000);

        // Same-tx LoanOfferCancel + MarginPositionOpen on the same offer_id MUST fail!
        let offer_id2 = blake3_hash(b"offer2", b"cancel-borrow-race");
        let offer_nft2 = loan_offer_nft_asset_id(&offer_id2);
        let pos_id2 = blake3_hash(b"pos2", b"cancel-borrow-race");
        let pos_nft2 = margin_position_nft_asset_id(&pos_id2);
        pool.active_loan_offers.insert(
            offer_id2,
            crate::pool::ShieldedLoanOfferRecord {
                offer_id: offer_id2,
                asset_id: usdc,
                principal_locked: 100,
                principal_borrowed: 0,
                apr_bps: 500,
                max_leverage_bps: 30_000,
                loan_offer_nft_id: offer_nft2,
            },
        );
        let offer_nft_note = PqNote::new(offer_nft2, 1, borrower.address(0), [24u8; 32]);
        let nft_pos = pool.insert_bridge_note_commitment(offer_nft_note.commitment()).unwrap();
        let race_note = PqNote::new(usdc, 50, borrower.address(0), [21u8; 32]);
        let col_pos = pool.insert_bridge_note_commitment(race_note.commitment()).unwrap();
        let race_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![
                        SpendPlan {
                            note: offer_nft_note,
                            position: nft_pos,
                        },
                        SpendPlan {
                            note: race_note,
                            position: col_pos,
                        },
                    ],
                    outputs: vec![
                        PqNote::new(usdc, 100, lender.address(0), [22u8; 32]),
                        PqNote::new(pos_nft2, 1, borrower.address(0), [25u8; 32]),
                    ],
                    swaps: vec![],
                    external_flows: vec![
                        ExternalValueFlow::LoanOfferCancel {
                            offer_id: offer_id2,
                            loan_offer_nft_id: offer_nft2,
                            asset_id: usdc,
                            refund_amount: 100,
                        },
                        ExternalValueFlow::MarginPositionOpen {
                            position_id: pos_id2,
                            offer_id: offer_id2,
                            collateral_asset_id: usdc,
                            collateral_amount: 50,
                            borrow_asset_id: usdc,
                            borrow_amount: 50,
                            position_nft_id: pos_nft2,
                        },
                    ],
                },
                &pool.state_tree,
                &borrower,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&race_tx, crate::pool::TxApplyPolicy::test_fixtures()),
            Err(PqPoolError::ConstraintUnsatisfied(_))
        ));

        // Exact u128::MAX boundary checks for `mul_le_mul_u128`.
        assert!(crate::pool::mul_le_mul_u128(u128::MAX, u128::MAX, u128::MAX, u128::MAX));
        assert!(!crate::pool::mul_le_mul_u128(u128::MAX, u128::MAX, u128::MAX, u128::MAX - 1));
        assert!(crate::pool::mul_le_mul_u128(u128::MAX - 1, u128::MAX, u128::MAX, u128::MAX));
        assert!(crate::pool::mul_le_mul_u128(1, 50, 50, 1));
        assert!(!crate::pool::mul_le_mul_u128(50, 1000, 1, 50));
    }

    #[test]
    fn test_gate2_mainnet_policy_and_state_commitment() {
        let um = asset_id_from_denom("upenumbra");
        let val_id = blake3_hash(b"val", b"mainnet-val-0");
        let unb_id = unbonding_asset_id(&val_id, 0);
        let alice = PqSpendKey::from_seed([0x99u8; 32]);
        let prover_qrom = PqTxProver::with_profile(SecurityProfile::Qrom128);
        let prover_cls = PqTxProver::with_profile(SecurityProfile::Classical100);

        let mut pool = PqShieldedPool::new();
        pool.min_security_profile = SecurityProfile::Qrom128;
        let root0 = pool.state_commitment();

        // 1. Mainnet policy MUST REJECT public privileged mints (PoolMigrateIn / FrostBridgeMint / IbcV1Mint)!
        let bad_mint = prover_qrom
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![],
                    outputs: vec![PqNote::new(um, 1_000_000, alice.address(0), [1u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::PoolMigrateIn {
                        asset_id: um,
                        amount: 1_000_000,
                        penumbra1_nullifier: [0xaa; 32],
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&bad_mint, TxApplyPolicy::mainnet()),
            Err(PqPoolError::UnauthorizedPrivilegedMint)
        ));

        // 2. Consensus-verified bridge note insertion advances state_commitment cleanly!
        let unb_note = PqNote::new(unb_id, 500_000, alice.address(0), [2u8; 32]);
        let pos = pool
            .insert_bridge_note_commitment(unb_note.commitment())
            .unwrap();
        let root1 = pool.state_commitment();
        assert_ne!(root0, root1, "state_commitment must reflect new pool notes");

        // 3. Mainnet min_security_profile MUST REJECT Classical100 downgrade!
        let cls_claim = prover_cls
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan {
                        note: unb_note.clone(),
                        position: pos,
                    }],
                    outputs: vec![PqNote::new(um, 500_000, alice.address(1), [3u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegateClaim {
                        validator_id: val_id,
                        unbonding_asset_id: unb_id,
                        um_asset_id: um,
                        unbonding_amount: 500_000,
                        penalty_bps: 0,
                        claimed_um: 500_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&cls_claim, TxApplyPolicy::mainnet()),
            Err(PqPoolError::UnbondingNotMature { .. })
        ));

        // 4. Advance 2 epochs (unbonding delay) -> Classical100 STILL rejected for SecurityProfileTooLow,
        //    while Qrom128 succeeds cleanly!
        pool.advance_epoch();
        pool.advance_epoch();
        let cls_mature = prover_cls
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 2,
                    spends: vec![SpendPlan {
                        note: unb_note.clone(),
                        position: pos,
                    }],
                    outputs: vec![PqNote::new(um, 500_000, alice.address(1), [4u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegateClaim {
                        validator_id: val_id,
                        unbonding_asset_id: unb_id,
                        um_asset_id: um,
                        unbonding_amount: 500_000,
                        penalty_bps: 0,
                        claimed_um: 500_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap()
            .0;
        assert!(matches!(
            pool.apply_tx_with_policy(&cls_mature, TxApplyPolicy::mainnet()),
            Err(PqPoolError::SecurityProfileTooLow)
        ));

        let qrom_mature = prover_qrom
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 2,
                    spends: vec![SpendPlan {
                        note: unb_note,
                        position: pos,
                    }],
                    outputs: vec![PqNote::new(um, 500_000, alice.address(1), [5u8; 32])],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegateClaim {
                        validator_id: val_id,
                        unbonding_asset_id: unb_id,
                        um_asset_id: um,
                        unbonding_amount: 500_000,
                        penalty_bps: 0,
                        claimed_um: 500_000,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .unwrap()
            .0;
        pool.apply_tx_with_policy(&qrom_mature, TxApplyPolicy::mainnet())
            .expect("mature Qrom128 claim succeeds on mainnet policy");
        assert_ne!(root1, pool.state_commitment());
    }

    #[test]
    fn test_shielded_da_pin_receipt_and_forgeries() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0xA1u8; 32]);
        let mallory = PqSpendKey::from_seed([0xB2u8; 32]);
        let prover = PqTxProver::with_profile(SecurityProfile::Qrom128);

        let mut pool = PqShieldedPool::new();
        pool.min_security_profile = SecurityProfile::Qrom128;

        // Seed Alice with 5 UM via consensus IBC mint.
        let fund_note = PqNote::new(um, 5_000_000, alice.address(0), [1u8; 32]);
        let fund_pos = pool
            .insert_bridge_note_commitment(fund_note.commitment())
            .expect("seed fund note");

        // 1. Alice pins an encrypted 4KB blob (locks 1 UM, receives unlinkable shielded PinReceipt + 4 UM change).
        let blob_hash = blake3_hash(b"encrypted-wallet-backup", b"ciphertext-padded-to-4096-bytes");
        let bucket = DaPinBucket::Small4Kb;
        let receipt_id = da_pin_receipt_asset_id(&blob_hash, bucket.tag());
        let receipt_note = PqNote::new(receipt_id, 1, alice.address(3), [2u8; 32]);
        let change_note = PqNote::new(um, 4_000_000, alice.address(4), [3u8; 32]);
        let pin_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: fund_note, position: fund_pos }],
                    outputs: vec![receipt_note.clone(), change_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DaPin {
                        blob_hash,
                        bucket,
                        um_asset_id: um,
                        receipt_nft_id: receipt_id,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .expect("prove DaPin")
            .0;
        let first_pos = pool.state_tree.len();
        pool.apply_tx_with_policy(&pin_tx, TxApplyPolicy::mainnet())
            .expect("mainnet accepts DaPin");
        assert!(pool.da_pins.active.contains_key(&blob_hash));
        assert_eq!(pool.da_pins.total_locked_deposit_uum, 1_000_000);

        // 2. Duplicate pin of the same blob_hash MUST be rejected!
        let dup_pin = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: change_note, position: first_pos + 1 }],
                    outputs: vec![
                        PqNote::new(receipt_id, 1, alice.address(5), [4u8; 32]),
                        PqNote::new(um, 3_000_000, alice.address(6), [5u8; 32]),
                    ],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DaPin {
                        blob_hash,
                        bucket,
                        um_asset_id: um,
                        receipt_nft_id: receipt_id,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .expect("prove dup DaPin")
            .0;
        assert!(pool.apply_tx_with_policy(&dup_pin, TxApplyPolicy::mainnet()).is_err());

        // 3. Mallory CANNOT unpin Alice's blob without spending Alice's PinReceipt note!
        let mallory_attempt = prover.prove_tx(
            &PqTransactionPlan {
                epoch: 0,
                spends: vec![],
                outputs: vec![PqNote::new(um, 1_000_000, mallory.address(0), [6u8; 32])],
                swaps: vec![],
                external_flows: vec![ExternalValueFlow::DaUnpin {
                    blob_hash,
                    bucket,
                    um_asset_id: um,
                    receipt_nft_id: receipt_id,
                }],
            },
            &pool.state_tree,
            &mallory,
        );
        assert!(mallory_attempt.is_err(), "Mallory must not unpin without PinReceipt");

        // 4. Alice CANNOT claim a 100 UM Large1Mb refund using her Small4Kb PinReceipt!
        let inflate_attempt = prover.prove_tx(
            &PqTransactionPlan {
                epoch: 0,
                spends: vec![SpendPlan { note: receipt_note.clone(), position: first_pos }],
                outputs: vec![PqNote::new(um, 100_000_000, alice.address(8), [7u8; 32])],
                swaps: vec![],
                external_flows: vec![ExternalValueFlow::DaUnpin {
                    blob_hash,
                    bucket: DaPinBucket::Large1Mb,
                    um_asset_id: um,
                    receipt_nft_id: da_pin_receipt_asset_id(&blob_hash, DaPinBucket::Large1Mb.tag()),
                }],
            },
            &pool.state_tree,
            &alice,
        );
        assert!(inflate_attempt.is_err(), "bucket escalation must fail in-circuit");

        // 5. Alice legitimately unpins by spending her shielded PinReceipt -> 100% UM deposit refunded to fresh unlinkable address!
        let refund_note = PqNote::new(um, 1_000_000, alice.address(9), [8u8; 32]);
        let unpin_tx = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: receipt_note, position: first_pos }],
                    outputs: vec![refund_note],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::DaUnpin {
                        blob_hash,
                        bucket,
                        um_asset_id: um,
                        receipt_nft_id: receipt_id,
                    }],
                },
                &pool.state_tree,
                &alice,
            )
            .expect("prove DaUnpin")
            .0;
        pool.apply_tx_with_policy(&unpin_tx, TxApplyPolicy::mainnet())
            .expect("mainnet accepts DaUnpin");
        assert!(!pool.da_pins.active.contains_key(&blob_hash));
        assert_eq!(pool.da_pins.total_locked_deposit_uum, 0);
    }

    #[test]
    fn parallel_preverified_batch_blocks_double_spend_and_matches_serial() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x41u8; 32]);
        let bob = PqSpendKey::from_seed([0x42u8; 32]);
        let prover = PqTxProver::new();

        let mut base = PqShieldedPool::new();
        let n1 = PqNote::new(um, 1_000, alice.address(0), [1u8; 32]);
        let n2 = PqNote::new(um, 2_000, alice.address(1), [2u8; 32]);
        let p1 = base.state_tree.insert(n1.commitment());
        let p2 = base.state_tree.insert(n2.commitment());
        base.valid_anchors.insert(base.state_tree.root());

        let (tx1, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n1.clone(), position: p1 }],
                    outputs: vec![PqNote::new(um, 1_000, bob.address(0), [11u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();
        let (tx2, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n2, position: p2 }],
                    outputs: vec![PqNote::new(um, 2_000, bob.address(1), [12u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();
        let (tx1_dup, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n1, position: p1 }],
                    outputs: vec![PqNote::new(um, 1_000, bob.address(2), [13u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();

        let mut serial_pool = base.clone();
        serial_pool.apply_tx_with_policy(&tx1, TxApplyPolicy::mainnet()).unwrap();
        serial_pool.apply_tx_with_policy(&tx2, TxApplyPolicy::mainnet()).unwrap();

        let mut par_pool = base;
        let anchors = par_pool.valid_anchors.clone();
        let min_prof = par_pool.min_security_profile;
        let m1 = verify_tx_independent_with_min_profile(&tx1, &anchors, min_prof, |_| false).unwrap();
        let m2 = verify_tx_independent_with_min_profile(&tx2, &anchors, min_prof, |_| false).unwrap();
        let mdup = verify_tx_independent_with_min_profile(&tx1_dup, &anchors, min_prof, |_| false).unwrap();

        par_pool.apply_tx_preverified(&tx1, TxApplyPolicy::mainnet(), m1).unwrap();
        par_pool.apply_tx_preverified(&tx2, TxApplyPolicy::mainnet(), m2).unwrap();
        assert_eq!(par_pool.state_commitment(), serial_pool.state_commitment());

        // Double-spend of n1 MUST be rejected sequentially even after independent verification passed.
        assert!(matches!(
            par_pool.apply_tx_preverified(&tx1_dup, TxApplyPolicy::mainnet(), mdup),
            Err(PqPoolError::NullifierAlreadySpent)
        ));
    }

    #[test]
    fn pq_state_tree_batch_matches_serial_insert() {
        let cms: Vec<Hash32> = (0u64..250)
            .map(|i| {
                let mut h = [0u8; 32];
                h[..8].copy_from_slice(&i.to_le_bytes());
                h[31] = 0x5a;
                h
            })
            .collect();

        let mut tree_serial = PqStateTree::new();
        for &cm in &cms {
            tree_serial.try_insert(cm).unwrap();
        }

        let mut tree_batch = PqStateTree::new();
        assert_eq!(tree_batch.try_insert_batch(&cms[..1]), Some(0));
        assert_eq!(tree_batch.try_insert_batch(&cms[1..58]), Some(1));
        assert_eq!(tree_batch.try_insert_batch(&cms[58..]), Some(58));

        assert_eq!(tree_serial.len(), tree_batch.len());
        assert_eq!(tree_serial.root(), tree_batch.root());
        for pos in [0u64, 1, 57, 58, 127, 128, 249] {
            assert_eq!(
                tree_serial.witness(pos),
                tree_batch.witness(pos),
                "witness mismatch at pos {pos}"
            );
        }
    }

    #[test]
    fn deferred_preverified_batch_matches_serial_root_and_blocks_double_spend() {
        let um = asset_id_from_denom("upenumbra");
        let alice = PqSpendKey::from_seed([0x51u8; 32]);
        let bob = PqSpendKey::from_seed([0x52u8; 32]);
        let prover = PqTxProver::new();

        let mut base = PqShieldedPool::new();
        let n1 = PqNote::new(um, 1_000, alice.address(0), [21u8; 32]);
        let n2 = PqNote::new(um, 2_000, alice.address(1), [22u8; 32]);
        let p1 = base.state_tree.insert(n1.commitment());
        let p2 = base.state_tree.insert(n2.commitment());
        base.valid_anchors.insert(base.state_tree.root());

        let (tx1, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n1.clone(), position: p1 }],
                    outputs: vec![PqNote::new(um, 1_000, bob.address(0), [31u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();
        let (tx2, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n2, position: p2 }],
                    outputs: vec![PqNote::new(um, 2_000, bob.address(1), [32u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();
        let (tx1_dup, _) = prover
            .prove_tx(
                &PqTransactionPlan {
                    epoch: 0,
                    spends: vec![SpendPlan { note: n1, position: p1 }],
                    outputs: vec![PqNote::new(um, 1_000, bob.address(2), [33u8; 32])],
                    swaps: vec![],
                    external_flows: vec![],
                },
                &base.state_tree,
                &alice,
            )
            .unwrap();

        let mut serial_pool = base.clone();
        serial_pool.apply_tx_with_policy(&tx1, TxApplyPolicy::mainnet()).unwrap();
        serial_pool.apply_tx_with_policy(&tx2, TxApplyPolicy::mainnet()).unwrap();

        let mut def_pool = base;
        let anchors = def_pool.valid_anchors.clone();
        let min_prof = def_pool.min_security_profile;
        let m1 = verify_tx_independent_with_min_profile(&tx1, &anchors, min_prof, |_| false).unwrap();
        let m2 = verify_tx_independent_with_min_profile(&tx2, &anchors, min_prof, |_| false).unwrap();
        let mdup = verify_tx_independent_with_min_profile(&tx1_dup, &anchors, min_prof, |_| false).unwrap();

        let start_pos = def_pool.state_tree.len();
        def_pool.apply_tx_preverified_deferred(&tx1, TxApplyPolicy::mainnet(), m1).unwrap();
        def_pool.apply_tx_preverified_deferred(&tx2, TxApplyPolicy::mainnet(), m2).unwrap();
        assert!(matches!(
            def_pool.apply_tx_preverified_deferred(&tx1_dup, TxApplyPolicy::mainnet(), mdup),
            Err(PqPoolError::NullifierAlreadySpent)
        ));
        def_pool.flush_deferred_state_tree(start_pos);

        assert_eq!(def_pool.state_tree.root(), serial_pool.state_tree.root());
        assert_eq!(def_pool.state_commitment(), serial_pool.state_commitment());
        assert!(def_pool.valid_anchors.contains(&def_pool.state_tree.root()));
    }
}
