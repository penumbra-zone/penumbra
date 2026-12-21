import PenumbraV2

-- Axiom census: every capstone theorem must depend ONLY on Lean's standard axioms
-- (`propext`, `Classical.choice`, `Quot.sound`) — ZERO `sorryAx`, ZERO custom axioms.

#print axioms PenumbraV2.GF128.packBits_injective
#print axioms PenumbraV2.enforce_bit_sound
#print axioms PenumbraV2.inv_or_zero_sound
#print axioms PenumbraV2.char2_sum_eq_one_unsound
#print axioms PenumbraV2.enforce_one_hot_sound
#print axioms PenumbraV2.isOneHotAt_unique
#print axioms PenumbraV2.full_adder_sound
#print axioms PenumbraV2.addBitsSpec_sound
#print axioms PenumbraV2.merkle_swap_sound
#print axioms PenumbraV2.tx_circuit_value_conservation
#print axioms PenumbraV2.vote_asset_membership_sound
#print axioms PenumbraV2.poker_card_onehot_sound
#print axioms PenumbraV2.ValidatorSet.quorum_intersection_gt_one_third
#print axioms PenumbraV2.ValidatorSet.simplex_accountable_safety
#print axioms PenumbraV2.ValidatorSet.nullify_finalize_accountable_safety
#print axioms PenumbraV2.restart_sync_grace_no_premature_nullify
#print axioms PenumbraV2.on_clock_tick_grace_preserves_window
#print axioms PenumbraV2.mainnet_policy_blocks_public_mint
#print axioms PenumbraV2.double_spend_impossible
#print axioms PenumbraV2.turnstile_cap_invariant
#print axioms PenumbraV2.legacy_freeze_stops_inflow
#print axioms PenumbraV2.CrossCheck.sum_bits_no_overflow_255_items
#print axioms PenumbraV2.CrossCheck.domain_tags_pairwise_distinct
#print axioms PenumbraV2.CrossCheck.gf128_mul_irreducible_poly
#print axioms PenumbraV2.TxBinding.public_flow_items_matches_full_delta
#print axioms PenumbraV2.TxBinding.public_flow_items_matches_visible_balance
#print axioms PenumbraV2.TxBinding.tx_body_to_circuit_value_conservation
#print axioms PenumbraV2.TxBinding.tx_statement_slot_bounds_sound
#print axioms PenumbraV2.TxBinding.effect_hash_body_binding
#print axioms PenumbraV2.AdmissionPolicy.release128_implies_release100
#print axioms PenumbraV2.AdmissionPolicy.release100_implies_experimental
#print axioms PenumbraV2.AdmissionPolicy.min_profile_admission_monotonic
#print axioms PenumbraV2.AdmissionPolicy.verify_with_policy_rejects_oversized_pcs
#print axioms PenumbraV2.AdmissionPolicy.verify_with_policy_rejects_ungrinded_nonces
#print axioms PenumbraV2.AdmissionPolicy.zerocheck_mask_poly_sum_zero
#print axioms PenumbraV2.KmsCustody.kms_init_inv
#print axioms PenumbraV2.KmsCustody.kms_step_preserves_inv
#print axioms PenumbraV2.KmsCustody.kms_multi_step_no_double_sign
#print axioms PenumbraV2.KmsCustody.custody_signer_no_equivocation
#print axioms PenumbraV2.KmsCustody.custody_quorum_intersection
#print axioms PenumbraV2.KmsCustody.custody_67_of_100_safety
