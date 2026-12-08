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
    #[error("TokenFactory mintable_enabled kill-switch is OFF (governance paused minting)")]
    MintingPaused,
    #[error("escrow TVL cap exceeded: requested risk-weighted TVL {requested_cents} cents > max {max_cents} cents backed by 67% staked UM")]
    SecurityBudgetExceeded { requested_cents: u128, max_cents: u128 },
    #[error("invalid zero or overflowing escrow amount")]
    InvalidAmount,
    #[error("duplicate slash rejected for validator #{0} generation {1}")]
    DuplicateSlash(usize, u64),
}

/// Cryptoeconomic accountability & dynamic TVL cap tying ZEC/BTC escrow capacity directly to
/// the DEX TWAP value of Penumbra's 67%-slashable bonded UM stake (plus TokenFactory-style
/// `MintCapability(seq)` monotonic anti-replay counters & governance kill-switch).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EscrowSecurityBudget {
    /// Total bonded UM across active validators (in whole UM units for clean USD valuation).
    pub total_bonded_um: u64,
    /// DEX TWAP price of 1 UM in micro-USDC (`450_000` = `$0.45`).
    pub um_price_micro_usdc: u64,
    /// DEX TWAP price of 1 ZEC in micro-USDC (`42_000_000` = `$42.00`).
    pub zec_price_micro_usdc: u64,
    /// DEX TWAP price of 1 BTC in micro-USDC (`95_000_000_000` = `$95,000.00`).
    pub btc_price_micro_usdc: u64,
    /// Safety overcollateralization ratio in bps (`15_000` = `1.50x` slashable UM per $1 risk-weighted TVL).
    pub safety_ratio_bps: u32,
    /// Risk weight for `2-of-3` nested rooms in bps (`5_000` = `0.50x`, since Penumbra Seat 3 cannot steal alone).
    pub nested_room_weight_bps: u32,
    /// Governance kill-switch mirroring `TokenFactoryParameters.mintable_enabled`.
    pub mintable_enabled: bool,
    /// Monotonic `TokenFactory` `MintCapability` sequence counter for `pZEC`.
    pub pzec_mint_seq: u64,
    /// Monotonic `TokenFactory` `MintCapability` sequence counter for `pBTC`.
    pub pbtc_mint_seq: u64,
    /// Active pooled `pZEC` supply in zatoshis (`1 ZEC = 100_000_000 zat`).
    pub escrowed_pzec_zat: u64,
    /// Active pooled `pBTC` supply in satoshis (`1 BTC = 100_000_000 sat`).
    pub escrowed_pbtc_sat: u64,
    /// Active open `2-of-3` nested ZEC room pots in zatoshis.
    pub open_nested_zec_zat: u64,
    /// Active open `2-of-3` nested BTC room pots in satoshis.
    pub open_nested_btc_sat: u64,
}

impl EscrowSecurityBudget {
    pub fn default_devnet(total_bonded_um: u64) -> Self {
        Self {
            total_bonded_um,
            um_price_micro_usdc: 450_000,         // $0.45 / UM (matches seeded DEX mid)
            zec_price_micro_usdc: 42_000_000,     // $42.00 / ZEC
            btc_price_micro_usdc: 95_000_000_000, // $95,000.00 / BTC
            safety_ratio_bps: 15_000,             // 1.50x overcollateralized
            nested_room_weight_bps: 5_000,        // 0.50x risk weight for 2-of-3 rooms
            mintable_enabled: true,
            pzec_mint_seq: 0,
            pbtc_mint_seq: 0,
            escrowed_pzec_zat: 0,
            escrowed_pbtc_sat: 0,
            open_nested_zec_zat: 0,
            open_nested_btc_sat: 0,
        }
    }

    /// Total USD value of all bonded UM (in whole USD cents).
    pub fn bonded_um_usd_cents(&self) -> u128 {
        (self.total_bonded_um as u128) * (self.um_price_micro_usdc as u128) / 10_000
    }

    /// Exact USD value of the `2/3` (67%) bonded UM that is objectively slashed on unauthorized L1 spend.
    pub fn slashable_67pct_usd_cents(&self) -> u128 {
        self.bonded_um_usd_cents() * 2 / 3
    }

    /// Dynamic maximum risk-weighted ZEC+BTC escrow TVL (in USD cents) allowed by staked UM.
    pub fn max_escrow_tvl_usd_cents(&self) -> u128 {
        let ratio = self.safety_ratio_bps.max(10_000) as u128;
        self.slashable_67pct_usd_cents() * 10_000 / ratio
    }

    fn zec_usd_cents_ceil(&self, zat: u64) -> u128 {
        ((zat as u128) * (self.zec_price_micro_usdc as u128)).div_ceil(1_000_000_000_000)
    }

    fn btc_usd_cents_ceil(&self, sat: u64) -> u128 {
        ((sat as u128) * (self.btc_price_micro_usdc as u128)).div_ceil(1_000_000_000_000)
    }

    fn risk_weighted_tvl_for(
        &self,
        pzec_zat: u64,
        pbtc_sat: u64,
        nested_zec_zat: u64,
        nested_btc_sat: u64,
    ) -> u128 {
        let pooled = self
            .zec_usd_cents_ceil(pzec_zat)
            .saturating_add(self.btc_usd_cents_ceil(pbtc_sat));
        let nested = self
            .zec_usd_cents_ceil(nested_zec_zat)
            .saturating_add(self.btc_usd_cents_ceil(nested_btc_sat));
        let nested_weighted = (nested * (self.nested_room_weight_bps as u128)).div_ceil(10_000);
        pooled.saturating_add(nested_weighted)
    }

    /// Gross USD value of all escrowed pooled pZEC + pBTC + open 2-of-3 rooms (in USD cents, rounded UP).
    pub fn gross_escrow_tvl_usd_cents(&self) -> u128 {
        self.zec_usd_cents_ceil(self.escrowed_pzec_zat)
            .saturating_add(self.btc_usd_cents_ceil(self.escrowed_pbtc_sat))
            .saturating_add(self.zec_usd_cents_ceil(self.open_nested_zec_zat))
            .saturating_add(self.btc_usd_cents_ceil(self.open_nested_btc_sat))
    }

    /// Risk-weighted USD TVL (1.0x pooled bridge custody + `nested_room_weight_bps` for 2-of-3 rooms, rounded UP).
    pub fn risk_weighted_tvl_usd_cents(&self) -> u128 {
        self.risk_weighted_tvl_for(
            self.escrowed_pzec_zat,
            self.escrowed_pbtc_sat,
            self.open_nested_zec_zat,
            self.open_nested_btc_sat,
        )
    }

    /// Collateralization ratio of slashable 67% UM over active risk-weighted TVL (`None` when TVL == 0).
    pub fn collateral_ratio(&self) -> Option<f64> {
        let tvl = self.risk_weighted_tvl_usd_cents();
        if tvl == 0 {
            None
        } else {
            Some((self.slashable_67pct_usd_cents() as f64) / (tvl as f64))
        }
    }

    /// Enforce kill-switch & dynamic staked-UM cap (evaluated on cumulative post-mint supply,
    /// rounded UP so dust splitting can NEVER bypass the TVL cap!), then advance `MintCapability(seq)`!
    pub fn check_and_record_mint(&mut self, is_btc: bool, amount: u64) -> Result<u64, ProxyError> {
        if !self.mintable_enabled {
            return Err(ProxyError::MintingPaused);
        }
        if amount == 0 {
            return Err(ProxyError::InvalidAmount);
        }
        let (new_pzec, new_pbtc) = if is_btc {
            let next = self
                .escrowed_pbtc_sat
                .checked_add(amount)
                .ok_or(ProxyError::InvalidAmount)?;
            (self.escrowed_pzec_zat, next)
        } else {
            let next = self
                .escrowed_pzec_zat
                .checked_add(amount)
                .ok_or(ProxyError::InvalidAmount)?;
            (next, self.escrowed_pbtc_sat)
        };
        let new_tvl = self.risk_weighted_tvl_for(
            new_pzec,
            new_pbtc,
            self.open_nested_zec_zat,
            self.open_nested_btc_sat,
        );
        let max_tvl = self.max_escrow_tvl_usd_cents();
        if new_tvl > max_tvl {
            return Err(ProxyError::SecurityBudgetExceeded {
                requested_cents: new_tvl,
                max_cents: max_tvl,
            });
        }
        self.escrowed_pzec_zat = new_pzec;
        self.escrowed_pbtc_sat = new_pbtc;
        if is_btc {
            self.pbtc_mint_seq = self.pbtc_mint_seq.saturating_add(1);
            Ok(self.pbtc_mint_seq)
        } else {
            self.pzec_mint_seq = self.pzec_mint_seq.saturating_add(1);
            Ok(self.pzec_mint_seq)
        }
    }

    /// Record an outbound burn/withdrawal (ALWAYS permitted even if TVL > cap so users are never trapped!).
    pub fn record_burn(&mut self, is_btc: bool, amount: u64) {
        if is_btc {
            self.escrowed_pbtc_sat = self.escrowed_pbtc_sat.saturating_sub(amount);
        } else {
            self.escrowed_pzec_zat = self.escrowed_pzec_zat.saturating_sub(amount);
        }
    }

    /// Check dynamic cap (at 0.5x nested risk weight, rounded UP on cumulative total) and record an open 2-of-3 nested escrow room.
    pub fn check_and_record_room_open(&mut self, is_btc: bool, pot_amount: u64) -> Result<(), ProxyError> {
        if !self.mintable_enabled {
            return Err(ProxyError::MintingPaused);
        }
        if pot_amount == 0 {
            return Err(ProxyError::InvalidAmount);
        }
        let (new_room_zec, new_room_btc) = if is_btc {
            let next = self
                .open_nested_btc_sat
                .checked_add(pot_amount)
                .ok_or(ProxyError::InvalidAmount)?;
            (self.open_nested_zec_zat, next)
        } else {
            let next = self
                .open_nested_zec_zat
                .checked_add(pot_amount)
                .ok_or(ProxyError::InvalidAmount)?;
            (next, self.open_nested_btc_sat)
        };
        let new_tvl = self.risk_weighted_tvl_for(
            self.escrowed_pzec_zat,
            self.escrowed_pbtc_sat,
            new_room_zec,
            new_room_btc,
        );
        let max_tvl = self.max_escrow_tvl_usd_cents();
        if new_tvl > max_tvl {
            return Err(ProxyError::SecurityBudgetExceeded {
                requested_cents: new_tvl,
                max_cents: max_tvl,
            });
        }
        self.open_nested_zec_zat = new_room_zec;
        self.open_nested_btc_sat = new_room_btc;
        Ok(())
    }

    /// Release TVL capacity when a 2-of-3 nested room settles.
    pub fn record_room_close(&mut self, is_btc: bool, pot_amount: u64) {
        if is_btc {
            self.open_nested_btc_sat = self.open_nested_btc_sat.saturating_sub(pot_amount);
        } else {
            self.open_nested_zec_zat = self.open_nested_zec_zat.saturating_sub(pot_amount);
        }
    }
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

        // Prune expired unbonding NFTs and block duplicate slashing of the same (generation, fault)!
        vault
            .unbonding_nfts
            .retain(|u| current_epoch <= u.slashable_until_epoch);
        if vault
            .slash_history
            .iter()
            .any(|r| r.blamed_generation == blamed_generation && r.fault == fault)
        {
            return Err(ProxyError::DuplicateSlash(validator_index, blamed_generation));
        }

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
            vault
                .unbonding_nfts
                .retain(|u| u.nft.generation != blamed_generation);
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
    /// while moving it into the unbonding-slash window (prevents revoke-and-steal!).
    pub fn revoke_operator_nft_at_epoch(
        &mut self,
        validator_index: usize,
        current_epoch: u64,
    ) -> Result<u64, ProxyError> {
        let vault = self
            .vaults
            .get_mut(&validator_index)
            .ok_or(ProxyError::VaultNotFound(validator_index))?;
        vault.current_generation += 1;
        if let Some(prev) = vault.active_nft.take() {
            let until = prev.issued_epoch.max(current_epoch).saturating_add(1);
            vault.unbonding_nfts.push(UnbondingOperatorNft {
                nft: prev,
                slashable_until_epoch: until,
            });
        }
        vault.pending_announcement = None;
        Ok(vault.current_generation)
    }

    /// Cold-key emergency kill-switch (convenience wrapper preserving unbonding slash window).
    pub fn revoke_operator_nft(&mut self, validator_index: usize) -> Result<u64, ProxyError> {
        let issued = self
            .vaults
            .get(&validator_index)
            .and_then(|v| v.active_nft.as_ref().map(|n| n.issued_epoch))
            .unwrap_or(0);
        self.revoke_operator_nft_at_epoch(validator_index, issued)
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
                    cached_base_view: u64::MAX,
                    cached_subtree_root: [0u8; 16],
                    voting_power: vault.voting_power,
                });
            } else {
                out.push(ValidatorIdentity {
                    index: idx,
                    validator_id: [0u8; 16],
                    epoch_root: [0u8; 16],
                    cached_base_view: u64::MAX,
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

        // 6. Cryptoeconomic Security Budget: 100,000 bonded UM @ $0.45 = $45,000 total,
        // 67% slashable = $30,000, max TVL @ 1.5x safety ratio = $20,000!
        let mut budget = EscrowSecurityBudget::default_devnet(100_000);
        assert_eq!(budget.bonded_um_usd_cents(), 4_500_000);
        assert_eq!(budget.slashable_67pct_usd_cents(), 3_000_000);
        assert_eq!(budget.max_escrow_tvl_usd_cents(), 2_000_000); // $20,000.00

        // Minting 0.1 BTC ($9,500) succeeds and increments TokenFactory MintCapability seq -> 1!
        let seq1 = budget.check_and_record_mint(true, 10_000_000).unwrap();
        assert_eq!(seq1, 1);
        // Minting another 0.2 BTC ($19,000 -> total $28,500 > $20,000 cap) MUST be rejected!
        assert!(matches!(
            budget.check_and_record_mint(true, 20_000_000),
            Err(ProxyError::SecurityBudgetExceeded { .. })
        ));
        // Opening a 0.2 BTC ($19,000) 2-of-3 nested room has 0.5x risk weight ($9,500 -> $19,000 <= $20,000) -> SUCCEEDS!
        budget.check_and_record_room_open(true, 20_000_000).unwrap();
        // Governance kill-switch pauses new mints while burns/withdrawals remain open!
        budget.mintable_enabled = false;
        assert!(matches!(
            budget.check_and_record_mint(false, 100_000_000),
            Err(ProxyError::MintingPaused)
        ));
        budget.record_burn(true, 10_000_000);
        assert_eq!(budget.escrowed_pbtc_sat, 0);
    }
}
