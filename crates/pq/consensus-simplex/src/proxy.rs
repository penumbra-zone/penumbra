//! Polkadot-style Keyless Escrow Vault + Penumbra-native Scoped `EscrowOperatorNFT` Proxy Registry.
//!
//! Allows every Penumbra validator to strictly compartmentalize operational keys:
//! 1. **Cold Validator Root Key**: offline / hardware / multisig. Sole sovereign owner of the
//!    validator's deterministic **Keyless Escrow Vault** (zero private key ever exists, like a
//!    Polkadot Pure Proxy). Mints, rotates, time-delays, or instantaneously revokes operator NFTs
//!    and sweeps accrued escrow fees.
//! 2. **Consensus Hot Key (`Simplex WOTS+C`)**: stays locked inside the consensus validator node.
//!    NEVER placed on the internet-facing dispute / `zebrad` / `bitcoind` / `zk.poker` machine.
//! 3. **Scoped `EscrowOperatorNFT` (Bearer Capability)**: minted by the cold key (like Penumbra
//!    LPNFTs / AuctionNFTs) and bound to an isolated hot PQ proxy key (`proxy_identity`) with an
//!    explicit permission bitmask (`DEPOSIT_WATCH`, `DISPUTE_JUDGE`, `FROST_SIGNER`, `FEE_CLAIM`),
//!    a monotonic `generation` nonce for instant revocation, and optional expiry / activation delay.

use std::collections::BTreeMap;

use ligerito_wots::Hash16;
use penumbra_pq_pool::{asset_id_from_denom, blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::simplex::ValidatorIdentity;

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ProxyError {
    #[error("validator #{0} has no registered keyless escrow vault")]
    VaultNotFound(usize),
    #[error("validator #{0} has no active EscrowOperatorNFT")]
    NoActiveOperatorNft(usize),
    #[error("EscrowOperatorNFT revoked: expected generation {expected}, got {got}")]
    NftRevoked { expected: u64, got: u64 },
    #[error("EscrowOperatorNFT expired at epoch {expired_at} (current epoch {current})")]
    NftExpired { expired_at: u64, current: u64 },
    #[error("EscrowOperatorNFT lacks required scope bitmask 0x{required:02x} (granted 0x{granted:02x})")]
    InsufficientScope { required: u8, granted: u8 },
    #[error("EscrowOperatorNFT asset ID mismatch")]
    InvalidNftAssetId,
    #[error("delayed proxy announcement not yet active: activates at epoch {activates_at}, current {current}")]
    AnnouncementNotReady { activates_at: u64, current: u64 },
    #[error("no pending delayed proxy announcement for validator #{0}")]
    NoPendingAnnouncement(usize),
}

/// Polkadot-style permission bitmask for an isolated validator `EscrowOperatorNFT`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscrowProxyScope(pub u8);

impl EscrowProxyScope {
    /// Allowed to watch Zcash/Bitcoin L1 nodes and sign `DepositAttestation`s.
    pub const DEPOSIT_WATCH: u8 = 0b0001;
    /// Allowed to verify `zk.poker` / OTC dispute transcripts and sign `DisputeVerdictCert`s.
    pub const DISPUTE_JUDGE: u8 = 0b0010;
    /// Allowed to hold `frostito` virtual shares and participate in L1 withdrawal / nested signing.
    pub const FROST_SIGNER: u8 = 0b0100;
    /// Allowed to sweep accrued escrow fees from the keyless vault (OFF by default!).
    pub const FEE_CLAIM: u8 = 0b1000;

    /// Standard compartmentalized operator scope: watch + judge + FROST sign, NO fee sweep,
    /// NO consensus voting, NO validator stake control.
    pub const OPERATOR_DEFAULT: Self = Self(Self::DEPOSIT_WATCH | Self::DISPUTE_JUDGE | Self::FROST_SIGNER);

    pub const fn new(bits: u8) -> Self {
        Self(bits)
    }

    pub const fn contains(self, required_bits: u8) -> bool {
        (self.0 & required_bits) == required_bits
    }
}

/// Derive the deterministic **keyless** escrow vault ID for a validator (no private key exists!).
pub fn derive_keyless_vault_id(validator_root_id: &Hash16) -> Hash32 {
    blake3_hash(b"penumbra2-keyless-escrow-vault-v1", validator_root_id)
}

/// Derive the Penumbra-native `AssetId` for a 1-of-1 `EscrowOperatorNFT`.
pub fn derive_operator_nft_asset_id(
    vault_id: &Hash32,
    generation: u64,
    scope: EscrowProxyScope,
) -> Hash32 {
    let denom = format!(
        "escrow_operator_nft/{}/{}/{:02x}",
        hex::encode(vault_id),
        generation,
        scope.0
    );
    asset_id_from_denom(&denom)
}

/// Penumbra-native 1-of-1 bearer capability NFT granting a hot machine scoped escrow/dispute rights
/// on behalf of a validator's keyless escrow vault (without ever exposing validator consensus/staking keys!).
#[derive(Clone, Debug)]
pub struct EscrowOperatorNft {
    pub nft_asset_id: Hash32,
    pub vault_id: Hash32,
    pub validator_index: usize,
    pub generation: u64,
    pub scope: EscrowProxyScope,
    /// Isolated hot PQ WOTS+C identity used ONLY by the dispute/escrow machine (never consensus!).
    pub proxy_identity: ValidatorIdentity,
    pub issued_epoch: u64,
    pub expires_epoch: Option<u64>,
    pub operator_label: String,
}

/// Polkadot-style time-delayed proxy rotation announcement (gives delegators/monitors an audit window).
#[derive(Clone, Debug)]
pub struct PendingProxyAnnouncement {
    pub scope: EscrowProxyScope,
    pub proxy_identity: ValidatorIdentity,
    pub announced_epoch: u64,
    pub activates_at_epoch: u64,
    pub expires_epoch: Option<u64>,
    pub operator_label: String,
}

/// Objective, cryptographically provable slashing faults for BTC/ZEC escrow operators.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum EscrowSlashFault {
    /// Operator signed an L1 ZEC/BTC FROST share or tx with NO finalized withdrawal or dispute verdict.
    UnauthorizedL1Spend { chain_tag: String, sighash_hex: String },
    /// Operator signed two conflicting dispute verdicts for the same room/view (equivocation).
    VerdictEquivocation { room_id: Hash32, view: u64 },
    /// Operator attested a fraudulent/non-mainnet/non-existent L1 deposit.
    FalseDepositAttestation { chain_tag: String, txid: String },
    /// Operator missed DKG/reshare/dispute signing deadlines (mild liveness penalty, does not wipe delegators).
    LivenessOffline { epoch: u64, missed_rounds: u32 },
}

impl EscrowSlashFault {
    /// Deterministic slash fraction in basis points (`10_000` = 100%).
    pub fn slash_bps(&self) -> u32 {
        match self {
            Self::UnauthorizedL1Spend { .. } => 10_000, // 100% slash for theft attempt
            Self::VerdictEquivocation { .. } => 10_000, // 100% slash for double-judging
            Self::FalseDepositAttestation { .. } => 2_500, // 25% slash for fraudulent mint attestation
            Self::LivenessOffline { .. } => 100, // 1% mild liveness penalty
        }
    }

    pub fn revokes_operator_nft(&self) -> bool {
        !matches!(self, Self::LivenessOffline { .. })
    }
}

/// Recorded slashing receipt applied to a validator's bonded stake.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SlashReceipt {
    pub validator_index: usize,
    pub blamed_generation: u64,
    pub fault: EscrowSlashFault,
    pub slash_bps: u32,
    pub stake_before: u64,
    pub stake_slashed: u64,
    pub stake_after: u64,
    pub nft_revoked: bool,
}

/// Retired operator NFT kept in the unbonding window until `frostito::reshare` rotates its shares out.
/// Prevents "rotate-and-steal": rotating keys preserves 100% of nominated stake, while old keys stay
/// objectively slashable until resharing finishes!
#[derive(Clone, Debug)]
pub struct UnbondingOperatorNft {
    pub nft: EscrowOperatorNft,
    pub slashable_until_epoch: u64,
}

/// Keyless pure-proxy vault owned by one validator's cold root identity.
#[derive(Clone, Debug)]
pub struct KeylessEscrowVault {
    pub validator_index: usize,
    pub validator_root_id: Hash16,
    pub vault_id: Hash32,
    pub voting_power: u64,
    pub consensus_key_generation: u64,
    pub current_generation: u64,
    pub active_nft: Option<EscrowOperatorNft>,
    /// Retired operator NFTs still slashable until `frostito::reshare` finishes.
    pub unbonding_nfts: Vec<UnbondingOperatorNft>,
    pub pending_announcement: Option<PendingProxyAnnouncement>,
    pub accrued_fees_zec: u64,
    pub accrued_fees_btc: u64,
    pub slash_history: Vec<SlashReceipt>,
}

/// On-chain registry mapping each validator's keyless escrow vault to its active scoped `EscrowOperatorNFT`.
#[derive(Clone, Debug, Default)]
pub struct EscrowProxyRegistry {
    pub vaults: BTreeMap<usize, KeylessEscrowVault>,
}

impl EscrowProxyRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register a validator's deterministic keyless escrow vault (`voting_power` from Penumbra staking).
    pub fn register_validator_vault(
        &mut self,
        validator_index: usize,
        validator_root_id: Hash16,
        voting_power: u64,
    ) -> Hash32 {
        let vault_id = derive_keyless_vault_id(&validator_root_id);
        self.vaults.insert(
            validator_index,
            KeylessEscrowVault {
                validator_index,
                validator_root_id,
                vault_id,
                voting_power,
                consensus_key_generation: 0,
                current_generation: 0,
                active_nft: None,
                unbonding_nfts: Vec::new(),
                pending_announcement: None,
                accrued_fees_zec: 0,
                accrued_fees_btc: 0,
                slash_history: Vec::new(),
            },
        );
        vault_id
    }

    /// Cold-key action: rotate the validator's hot consensus session key WITHOUT changing the
    /// validator's root identity or losing ANY nominated stake!
    pub fn rotate_consensus_key(
        &mut self,
        validator_index: usize,
    ) -> Result<u64, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;
        vault.consensus_key_generation += 1;
        Ok(vault.consensus_key_generation)
    }

    /// Cold-key action: mint a new 1-of-1 `EscrowOperatorNFT` bound to an isolated hot `proxy_identity`,
    /// incrementing `current_generation` to instantaneously revoke any prior operator NFT!
    #[allow(clippy::too_many_arguments)]
    pub fn mint_operator_nft(
        &mut self,
        validator_index: usize,
        scope: EscrowProxyScope,
        proxy_identity: ValidatorIdentity,
        current_epoch: u64,
        expires_epoch: Option<u64>,
        operator_label: impl Into<String>,
    ) -> Result<EscrowOperatorNft, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;
        vault.current_generation += 1;
        let generation = vault.current_generation;
        let nft_asset_id = derive_operator_nft_asset_id(&vault.vault_id, generation, scope);

        // Bind proxy identity cleanly to validator_index and inherit exact bonded voting_power.
        let mut bound_proxy = proxy_identity;
        bound_proxy.index = validator_index;
        bound_proxy.voting_power = vault.voting_power;

        let nft = EscrowOperatorNft {
            nft_asset_id,
            vault_id: vault.vault_id,
            validator_index,
            generation,
            scope,
            proxy_identity: bound_proxy,
            issued_epoch: current_epoch,
            expires_epoch,
            operator_label: operator_label.into(),
        };
        // Move prior active NFT into the unbonding-slash window (1 epoch / until reshare finishes)
        // so rotating keys preserves 100% of nominated stake WITHOUT creating a rotate-and-steal loophole!
        if let Some(prev) = vault.active_nft.take() {
            vault.unbonding_nfts.push(UnbondingOperatorNft {
                nft: prev,
                slashable_until_epoch: current_epoch.saturating_add(1),
            });
        }
        vault.active_nft = Some(nft.clone());
        vault.pending_announcement = None;
        Ok(nft)
    }

    /// Apply an objective escrow slash against a validator's bonded stake for misbehavior by either
    /// its active `EscrowOperatorNFT` OR a recently rotated NFT still inside its reshare unbonding window.
    pub fn apply_escrow_slash(
        &mut self,
        validator_index: usize,
        blamed_generation: u64,
        current_epoch: u64,
        fault: EscrowSlashFault,
    ) -> Result<SlashReceipt, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;

        let is_active = vault
            .active_nft
            .as_ref()
            .is_some_and(|n| n.generation == blamed_generation);
        let is_unbonding = vault.unbonding_nfts.iter().any(|u| {
            u.nft.generation == blamed_generation && current_epoch <= u.slashable_until_epoch
        });
        if !is_active && !is_unbonding {
            return Err(ProxyError::NftRevoked {
                expected: vault.current_generation,
                got: blamed_generation,
            });
        }

        let slash_bps = fault.slash_bps();
        let stake_before = vault.voting_power;
        let stake_slashed = ((stake_before as u128) * (slash_bps as u128) / 10_000) as u64;
        let stake_after = stake_before.saturating_sub(stake_slashed);
        vault.voting_power = stake_after;

        let nft_revoked = fault.revokes_operator_nft();
        if nft_revoked {
            vault.current_generation += 1;
            vault.active_nft = None;
            vault.pending_announcement = None;
        } else if let Some(active) = vault.active_nft.as_mut() {
            active.proxy_identity.voting_power = stake_after;
        }

        let receipt = SlashReceipt {
            validator_index,
            blamed_generation,
            fault,
            slash_bps,
            stake_before,
            stake_slashed,
            stake_after,
            nft_revoked,
        };
        vault.slash_history.push(receipt.clone());
        Ok(receipt)
    }

    /// Polkadot-style time-delayed proxy rotation: announce a new operator NFT that activates after `delay_epochs`.
    #[allow(clippy::too_many_arguments)]
    pub fn announce_delayed_rotation(
        &mut self,
        validator_index: usize,
        scope: EscrowProxyScope,
        proxy_identity: ValidatorIdentity,
        current_epoch: u64,
        delay_epochs: u64,
        expires_epoch: Option<u64>,
        operator_label: impl Into<String>,
    ) -> Result<u64, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;
        let activates_at = current_epoch.saturating_add(delay_epochs);
        vault.pending_announcement = Some(PendingProxyAnnouncement {
            scope,
            proxy_identity,
            announced_epoch: current_epoch,
            activates_at_epoch: activates_at,
            expires_epoch,
            operator_label: operator_label.into(),
        });
        Ok(activates_at)
    }

    /// Finalize a previously announced delayed proxy rotation once `current_epoch >= activates_at_epoch`.
    pub fn finalize_delayed_rotation(
        &mut self,
        validator_index: usize,
        current_epoch: u64,
    ) -> Result<EscrowOperatorNft, ProxyError> {
        let ann = {
            let vault = self
                .vaults
                .get(&validator_index)
                .ok_or(ProxyError::VaultNotFound(validator_index))?;
            let ann = vault
                .pending_announcement
                .clone()
                .ok_or(ProxyError::NoPendingAnnouncement(validator_index))?;
            if current_epoch < ann.activates_at_epoch {
                return Err(ProxyError::AnnouncementNotReady {
                    activates_at: ann.activates_at_epoch,
                    current: current_epoch,
                });
            }
            ann
        };
        self.mint_operator_nft(
            validator_index,
            ann.scope,
            ann.proxy_identity,
            current_epoch,
            ann.expires_epoch,
            ann.operator_label,
        )
    }

    /// Cold-key emergency kill-switch: immediately revoke the active `EscrowOperatorNFT`
    /// without touching the validator's consensus key or staking state!
    pub fn revoke_operator_nft(&mut self, validator_index: usize) -> Result<u64, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;
        vault.current_generation += 1;
        vault.active_nft = None;
        vault.pending_announcement = None;
        Ok(vault.current_generation)
    }

    /// Verify a presented `EscrowOperatorNft` capability for `required_scope` at `current_epoch`.
    pub fn verify_nft_capability(
        &self,
        nft: &EscrowOperatorNft,
        required_scope: u8,
        current_epoch: u64,
    ) -> Result<u64, ProxyError> {
        let vault = self
            .vaults
            .get(&nft.validator_index)
            .ok_or(ProxyError::VaultNotFound(nft.validator_index))?;
        let active = vault
            .active_nft
            .as_ref()
            .ok_or(ProxyError::NoActiveOperatorNft(nft.validator_index))?;
        if nft.generation != vault.current_generation || active.generation != nft.generation {
            return Err(ProxyError::NftRevoked {
                expected: vault.current_generation,
                got: nft.generation,
            });
        }
        let expected_asset =
            derive_operator_nft_asset_id(&vault.vault_id, nft.generation, nft.scope);
        if nft.nft_asset_id != expected_asset || active.nft_asset_id != nft.nft_asset_id {
            return Err(ProxyError::InvalidNftAssetId);
        }
        if let Some(exp) = nft.expires_epoch {
            if current_epoch > exp {
                return Err(ProxyError::NftExpired {
                    expired_at: exp,
                    current: current_epoch,
                });
            }
        }
        if !nft.scope.contains(required_scope) {
            return Err(ProxyError::InsufficientScope {
                required: required_scope,
                granted: nft.scope.0,
            });
        }
        Ok(vault.voting_power)
    }

    /// Check whether `validator_index` currently has an active, non-expired operator NFT covering `required_scope`.
    pub fn is_authorized(
        &self,
        validator_index: usize,
        required_scope: u8,
        current_epoch: u64,
    ) -> bool {
        let Some(vault) = self.vaults.get(&validator_index) else {
            return false;
        };
        let Some(nft) = vault.active_nft.as_ref() else {
            return false;
        };
        self.verify_nft_capability(nft, required_scope, current_epoch)
            .is_ok()
    }

    /// Build the dense `Vec<ValidatorIdentity>` authorized for `required_scope` at `current_epoch`,
    /// preserving the denominator (`total_power` of all registered vaults!) while assigning
    /// `voting_power = 0` to any validator whose proxy is missing, revoked, expired, or out-of-scope!
    ///
    /// Crucially, total network stake in the denominator STILL counts every registered validator,
    /// so revoking a compromised proxy NEVER lowers the `> 2/3` quorum threshold!
    pub fn scoped_identities_for_quorum(
        &self,
        required_scope: u8,
        current_epoch: u64,
    ) -> Vec<ValidatorIdentity> {
        let max_idx = self.vaults.keys().copied().max().map(|m| m + 1).unwrap_or(0);
        let mut out = Vec::with_capacity(max_idx);
        for idx in 0..max_idx {
            if let Some(vault) = self.vaults.get(&idx) {
                if let Some(nft) = vault.active_nft.as_ref() {
                    if self
                        .verify_nft_capability(nft, required_scope, current_epoch)
                        .is_ok()
                    {
                        out.push(nft.proxy_identity.clone());
                        continue;
                    }
                }
                // Validator exists and counts toward total_power denominator,
                // but its proxy key is inert (cannot verify any signature with this placeholder ID).
                out.push(ValidatorIdentity {
                    index: idx,
                    validator_id: [0u8; 16],
                    epoch_root: [0u8; 16],
                    cached_base_view: 0,
                    cached_subtree_root: [0u8; 16],
                    voting_power: vault.voting_power,
                });
            } else {
                out.push(ValidatorIdentity {
                    index: idx,
                    validator_id: [0u8; 16],
                    epoch_root: [0u8; 16],
                    cached_base_view: 0,
                    cached_subtree_root: [0u8; 16],
                    voting_power: 0,
                });
            }
        }
        out
    }

    /// Credit escrow protocol fees directly into the keyless vaults proportionally to bonded stake.
    pub fn credit_protocol_fee(&mut self, is_zcash: bool, total_fee: u64) {
        let total_power: u128 = self.vaults.values().map(|v| v.voting_power as u128).sum();
        if total_power == 0 || total_fee == 0 {
            return;
        }
        for vault in self.vaults.values_mut() {
            let share = ((total_fee as u128) * (vault.voting_power as u128) / total_power) as u64;
            if is_zcash {
                vault.accrued_fees_zec = vault.accrued_fees_zec.saturating_add(share);
            } else {
                vault.accrued_fees_btc = vault.accrued_fees_btc.saturating_add(share);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custody::{CustodyChain, StakeWeightedAllocation};
    use crate::escrow::{DisputeClaim, DisputeVerdictCert, ZcashNestedEscrowRoom, SEAT_ALICE};
    use crate::simplex::SimplexValidatorNode;

    #[test]
    fn test_keyless_vault_scoped_operator_nft_rotation_preserves_stake_and_slashing() {
        let stakes = [35u64, 25, 15, 10, 8, 5, 2]; // sum = 100, quorum >= 67
        let mut reg = EscrowProxyRegistry::new();

        // Validator consensus keys stay offline/locked on consensus boxes;
        // separate hot PQ proxy keys live on the dispute/escrow boxes!
        let mut proxy_nodes = Vec::new();
        for (i, &stake) in stakes.iter().enumerate() {
            let root_id = [0xA0u8 + i as u8; 16];
            let vault_id = reg.register_validator_vault(i, root_id, stake);
            assert_eq!(vault_id, derive_keyless_vault_id(&root_id));

            let hot_seed = [0xB0u8 + i as u8; 32];
            let hot_node = SimplexValidatorNode::new(i, hot_seed, 0, 2);
            // Validator 2 only gets DEPOSIT_WATCH (NOT DISPUTE_JUDGE!) to verify scope isolation.
            let scope = if i == 2 {
                EscrowProxyScope::new(EscrowProxyScope::DEPOSIT_WATCH)
            } else {
                EscrowProxyScope::OPERATOR_DEFAULT
            };
            let nft = reg
                .mint_operator_nft(
                    i,
                    scope,
                    hot_node.public_identity(),
                    0,
                    Some(10),
                    format!("dispute-box-{i}"),
                )
                .unwrap();
            assert_eq!(nft.generation, 1);
            assert_eq!(nft.proxy_identity.voting_power, stake);
            proxy_nodes.push((hot_seed, hot_node, nft));
        }

        // 1. Validator 2 (DEPOSIT_WATCH only) MUST fail DISPUTE_JUDGE scope check!
        assert!(matches!(
            reg.verify_nft_capability(&proxy_nodes[2].2, EscrowProxyScope::DISPUTE_JUDGE, 0),
            Err(ProxyError::InsufficientScope { .. })
        ));
        assert!(reg
            .verify_nft_capability(&proxy_nodes[2].2, EscrowProxyScope::DEPOSIT_WATCH, 0)
            .is_ok());

        // 2. Upgrade Validator 2 via Polkadot-style delayed proxy announcement (activates at epoch 2)
        let v2_new_seed = [0xC2u8; 32];
        let v2_new_node = SimplexValidatorNode::new(2, v2_new_seed, 0, 2);
        let act_ep = reg
            .announce_delayed_rotation(
                2,
                EscrowProxyScope::OPERATOR_DEFAULT,
                v2_new_node.public_identity(),
                0,
                2,
                Some(20),
                "dispute-box-2-v2",
            )
            .unwrap();
        assert_eq!(act_ep, 2);
        assert!(matches!(
            reg.finalize_delayed_rotation(2, 1),
            Err(ProxyError::AnnouncementNotReady { .. })
        ));
        let v2_nft_gen2 = reg.finalize_delayed_rotation(2, 2).unwrap();
        assert_eq!(v2_nft_gen2.generation, 2);
        // CRITICAL: Rotating keys preserved 100% of Validator 2's nominated stake!
        assert_eq!(reg.vaults[&2].voting_power, 15);
        assert_eq!(v2_nft_gen2.proxy_identity.voting_power, 15);
        // Old gen-1 NFT is immediately revoked for new actions!
        assert!(matches!(
            reg.verify_nft_capability(&proxy_nodes[2].2, EscrowProxyScope::DEPOSIT_WATCH, 2),
            Err(ProxyError::NftRevoked { expected: 2, got: 1 })
        ));

        // 3. Consensus key rotation also preserves 100% of nominated stake!
        let cgen = reg.rotate_consensus_key(0).unwrap();
        assert_eq!(cgen, 1);
        assert_eq!(reg.vaults[&0].voting_power, 35);

        // 4. End-to-end nested zk.poker dispute using ONLY isolated hot EscrowOperatorNFT keys!
        let pairs: Vec<(usize, u64)> = stakes.iter().enumerate().map(|(i, &s)| (i, s)).collect();
        let alloc = StakeWeightedAllocation::from_stakes(&pairs, 100).unwrap();
        let room_id = blake3_hash(b"zk.poker-proxy-test", b"room-99");
        let room = ZcashNestedEscrowRoom::open(room_id, alloc).unwrap();
        let sighash = b"zk.poker-proxy-dispute-payout".to_vec();
        let claim = DisputeClaim {
            room_id,
            chain: CustodyChain::ZcashOrchard,
            winner_seat: SEAT_ALICE,
            pot_amount: 10_000_000,
            escrow_fee_bps: 100,
            transcript_hash: [0x77u8; 32],
            payout_sighash: sighash.clone(),
        };
        let digest = claim.verdict_digest();
        // Coalition [0, 1, 2] = 35+25+15 = 75% stake, signed by their isolated hot proxy keys!
        let sigs = vec![
            (
                0,
                proxy_nodes[0]
                    .1
                    .epoch_tree
                    .derive_subtree_for_view(proxy_nodes[0].0, 0)
                    .sign_notarize(0, &digest),
            ),
            (
                1,
                proxy_nodes[1]
                    .1
                    .epoch_tree
                    .derive_subtree_for_view(proxy_nodes[1].0, 0)
                    .sign_notarize(0, &digest),
            ),
            (
                2,
                v2_new_node
                    .epoch_tree
                    .derive_subtree_for_view(v2_new_seed, 0)
                    .sign_notarize(0, &digest),
            ),
        ];
        let verdict = DisputeVerdictCert {
            claim,
            view: 0,
            signatures: sigs,
        };
        let settled = room
            .settle_dispute_via_proxy(&verdict, &reg, 2, &[0, 1, 2], &sighash)
            .expect("isolated hot EscrowOperatorNFT quorum must settle nested dispute");
        assert!(settled.verified);

        // 5. Anti-rotate-and-steal slashing: Validator 2's OLD gen-1 key is STILL objectively
        // slashable inside its reshare unbonding window (epoch <= 3)!
        let slash = reg
            .apply_escrow_slash(
                2,
                1,
                2,
                EscrowSlashFault::FalseDepositAttestation {
                    chain_tag: "zcash-orchard".into(),
                    txid: "badtx".into(),
                },
            )
            .expect("rotated old key inside unbonding window must remain slashable");
        assert_eq!(slash.slash_bps, 2_500);
        assert_eq!(slash.stake_before, 15);
        assert_eq!(slash.stake_slashed, 3);
        assert_eq!(slash.stake_after, 12);
        assert!(slash.nft_revoked);
        assert!(!reg.is_authorized(2, EscrowProxyScope::DISPUTE_JUDGE, 2));
    }
}
