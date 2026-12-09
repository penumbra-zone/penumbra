//! `penumbra-pq-pool`: the `penumbra-2` coexisting post-quantum shielded pool & DEX tx engine.

pub mod circuit;
pub mod keys;
pub mod memo;
pub mod pool;
pub mod tree;
pub mod tx;
pub mod wallet;

pub use circuit::{PqR1csBuilder, R1csZeroCheckProof};

pub use keys::{
    asset_id_from_denom, blake3_hash, derive_canonical_nullifier, derive_epoch_nullifier, AssetId,
    Hash32, NoteCommitment, NoteWotsAuth, Nullifier, PqAddress, PqNote, PqSpendKey,
};
pub use memo::{
    DaMemoTier, MemoError, PqEncryptedMemo, MEMO_BUCKET_EXTENDED, MEMO_BUCKET_STANDARD,
};
pub use pool::{PendingFrostWithdrawal, PendingIbcV2Packet, PqShieldedPool};
pub use tree::{
    merkle_root_slice, prove_epoch_non_membership, prove_sorted_inclusion,
    verify_epoch_non_membership, verify_sorted_inclusion, BatchSwapOutputAccumulator,
    BatchSwapOutputData, MerklePath, PqStateTree, SortedEpochInclusionProof,
    SortedEpochNonMembershipProof, TachyonNullifierAccumulator, MAX_TREE_LEAVES, TREE_DEPTH,
};
pub use tx::{
    verify_tx_independent, ExternalValueFlow, PqPoolError, PqSwapBody, PqTransaction,
    PqTransactionBody, PqTransactionPlan, PqTxProver, SecurityProfile, SpendPlan, TxProveMetrics,
    TxVerifyMetrics, MAX_LIGERITO_PROOF_BYTES,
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
        let v1 = pool.apply_tx(&tx1).unwrap();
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
        let mid = bad_proof_tx.ligerito_hvzk_proof.len() / 2;
        bad_proof_tx.ligerito_hvzk_proof[mid] ^= 1;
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
        bad_r1cs_tx.r1cs_zerocheck.round_polys[0][1] ^= 1;
        assert!(matches!(
            verify_tx_independent(&bad_r1cs_tx, &pool.valid_anchors, |_| false),
            Err(PqPoolError::ConstraintUnsatisfied(_))
        ));
        assert!(m2.r1cs_constraints >= 1_200);

        // (d) Honest tx applies cleanly, queues FROST withdrawal, and blocks double-spend!
        pool.apply_tx(&tx2).unwrap();
        assert_eq!(pool.pending_frost_withdrawals.len(), 1);
        assert_eq!(pool.pending_frost_withdrawals[0].amount, 150);
        assert!(pool.apply_tx(&tx2).is_err()); // double-spend rejected!

        // 4. HVZK simulator check: zero-witness simulated proof passes Ligerito verifier!
        let sim_bytes = prover.simulate_tx_hvzk(&tx2.body, &tx2.r1cs_zerocheck).unwrap();
        let mut sim_tx = tx2.clone();
        sim_tx.ligerito_hvzk_proof = sim_bytes;
        assert!(verify_tx_independent(&sim_tx, &pool.valid_anchors, |_| false).is_ok());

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
        pool.apply_tx(&frost_tx).unwrap();
        assert!(matches!(
            pool.apply_tx(&frost_tx),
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
            pool.apply_tx(&cap_bypass_tx),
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
            pool.apply_tx(&dup_p1_tx),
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
        pool.apply_tx(&mig_tx).unwrap();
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
        pool.apply_tx(&spend_ep0).unwrap();
        // Advance epoch -> prunes epoch 0 active nullifiers!
        pool.advance_epoch();
        assert_eq!(pool.nullifiers.active_len(), 0);
        // Replaying spend_ep0 MUST be rejected with InvalidEpoch (not silently accepted!)
        assert!(matches!(
            pool.apply_tx(&spend_ep0),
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
}
