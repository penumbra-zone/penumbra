//! Unified On-Chain Asset Registry stored in Penumbra QMDB state with ZODA DA hash-pinned icons.
//!
//! Replaces external GitHub/npm `@penumbrafi/registry` PRs with one protocol-level source of truth:
//! - **Canonical tier (genesis / governance)**: `UM`, `opZEC`, `pBTC`, `USDC`, `ETH`, `BNB` with reserved
//!   tickers (including future `bpZEC` for Bonsai) so no arbitrary launch can spoof core assets.
//! - **Community -> Verified tier (TokenFactory)**: Every fair-launch token automatically registers
//!   its core metadata (`~250 B` in QMDB state: `symbol`, `name`, `decimals`, `description`,
//!   `icon_hash = BLAKE3(icon_bytes)`, `launch_zoda_root`) in the launch block.
//! - **Content-addressed icons**: Raw SVG/PNG/WebP bytes (`<= 16 KB`) are pinned forever by their
//!   32-byte BLAKE3 hash (zero mutable URLs, zero logo-swap rugs, sanitized against `<script>`).

use std::collections::BTreeMap;

use penumbra_pq_pool::{asset_id_from_denom, blake3_hash};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Maximum raw icon payload size (16 KB) pinned via `icon_hash` through ZODA DA.
pub const MAX_ICON_BYTES: usize = 16 * 1024;

/// Core tickers permanently reserved for `Canonical` / governance-registered assets.
pub const RESERVED_TICKERS: &[&str] = &[
    "UM", "PENUMBRA", "USDC", "USDT", "BUSD", "ZEC", "PZEC", "OPZEC", "BPZEC", "BTC", "PBTC",
    "ETH", "PETH", "WBTC", "BNB",
];

#[derive(Debug, Error, PartialEq, Eq)]
pub enum RegistryError {
    #[error("symbol '{0}' is reserved for canonical protocol/bridge assets")]
    ReservedTicker(String),
    #[error("invalid metadata: {0}")]
    InvalidMetadata(String),
    #[error("icon payload too large: {got} bytes > max {max} bytes")]
    IconTooLarge { got: usize, max: usize },
    #[error("unsafe SVG icon rejected (contains active script or event handler)")]
    UnsafeSvgIcon,
    #[error("asset {0} not found in on-chain registry")]
    AssetNotFound(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AssetTier {
    /// Core protocol & official bridge assets seeded at genesis or via governance.
    Canonical,
    /// Graduated bonding-curve or community-curated TokenFactory assets.
    Verified,
    /// Newly launched permissionless TokenFactory assets (instant 3 s finality).
    Community,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum AssetOrigin {
    Native,
    FrostEscrow { chain_tag: String },
    IbcV2Evm { evm_chain_id: u64, contract: String },
    TokenFactory { token_id: String },
}

/// Canonical on-chain asset entry (~250 bytes in QMDB state, zero external registry PR required).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnChainAssetMetadata {
    pub asset_id: String,
    pub base: String,
    pub display: String,
    pub symbol: String,
    pub name: String,
    pub decimals: u8,
    pub description: String,
    pub tier: AssetTier,
    pub origin: AssetOrigin,
    /// Content-addressed BLAKE3 hash of the icon bytes (`GET /icon/{icon_hash}`).
    pub icon_hash: Option<String>,
    pub icon_mime: Option<String>,
    /// ZODA DA root of the block that published this token's metadata & icon bytes.
    pub launch_zoda_root: Option<String>,
    pub registered_height: u64,
}

/// Complete `/registry.json` snapshot served directly by `pd` for Veil, Zafu, `pcli`, and bots.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OnChainRegistrySnapshot {
    pub chain_id: String,
    pub registry_version: u64,
    pub total_assets: usize,
    pub reserved_tickers: Vec<String>,
    pub assets: Vec<OnChainAssetMetadata>,
}

/// Stored content-addressed icon blob verified against `BLAKE3(bytes) == icon_hash`.
#[derive(Clone, Debug)]
pub struct VerifiedIconBlob {
    pub mime: String,
    pub bytes: Vec<u8>,
}

/// Protocol-level on-chain asset registry & ZODA-pinned icon cache.
#[derive(Clone, Debug)]
pub struct OnChainRegistry {
    pub chain_id: String,
    pub version: u64,
    pub assets: BTreeMap<String, OnChainAssetMetadata>,
    pub icons: BTreeMap<String, VerifiedIconBlob>,
}

/// Validate icon size, binary magic headers, and strict SVG active-content allowlist before hashing/storing.
pub fn validate_and_hash_icon(mime: &str, bytes: &[u8]) -> Result<String, RegistryError> {
    if bytes.is_empty() {
        return Err(RegistryError::InvalidMetadata("empty icon bytes".into()));
    }
    if bytes.len() > MAX_ICON_BYTES {
        return Err(RegistryError::IconTooLarge {
            got: bytes.len(),
            max: MAX_ICON_BYTES,
        });
    }
    match mime {
        "image/png" => {
            if bytes.len() < 8 || &bytes[..8] != b"\x89PNG\r\n\x1a\n" {
                return Err(RegistryError::InvalidMetadata(
                    "invalid PNG magic header".into(),
                ));
            }
        }
        "image/jpeg" => {
            if bytes.len() < 3 || &bytes[..3] != b"\xff\xd8\xff" {
                return Err(RegistryError::InvalidMetadata(
                    "invalid JPEG magic header".into(),
                ));
            }
        }
        "image/webp" => {
            if bytes.len() < 12 || &bytes[..4] != b"RIFF" || &bytes[8..12] != b"WEBP" {
                return Err(RegistryError::InvalidMetadata(
                    "invalid WebP magic header".into(),
                ));
            }
        }
        "image/svg+xml" => {
            let text = std::str::from_utf8(bytes).map_err(|_| RegistryError::UnsafeSvgIcon)?;
            let trimmed = text.trim_start_matches(|c: char| c.is_whitespace() || c == '\u{feff}');
            let trimmed_lower = trimmed.to_lowercase();
            // Require an actual <svg> root (optionally preceded by <?xml ...?>)
            let after_xml = if trimmed_lower.starts_with("<?xml") {
                trimmed_lower
                    .split_once("?>")
                    .map(|(_, rest)| rest.trim_start())
                    .unwrap_or("")
            } else {
                trimmed_lower.as_str()
            };
            if !after_xml.starts_with("<svg") {
                return Err(RegistryError::UnsafeSvgIcon);
            }
            // Strip ASCII whitespace & NULs so obfuscated `on load =`, `java\tscript:`, `<script\n>` cannot slip through!
            let compact: String = trimmed_lower
                .chars()
                .filter(|c| !c.is_ascii_whitespace() && *c != '\0')
                .collect();
            let forbidden = [
                "<script",
                "<foreignobject",
                "<iframe",
                "<object",
                "<embed",
                "<use",
                "<animate",
                "<set",
                "<!doctype",
                "<!entity",
                "javascript:",
                "vbscript:",
                "data:text/html",
                "xlink:href",
                "href=",
                "&#",
            ];
            if forbidden.iter().any(|pat| compact.contains(pat)) {
                return Err(RegistryError::UnsafeSvgIcon);
            }
            // Reject ANY inline DOM event handler attribute (`on[a-z]+\s*=`)
            let raw_bytes = trimmed_lower.as_bytes();
            let mut i = 0usize;
            while i + 3 < raw_bytes.len() {
                let preceded_by_sep = i == 0
                    || matches!(
                        raw_bytes[i - 1],
                        b' ' | b'\t' | b'\n' | b'\r' | b'/' | b'<' | b'"' | b'\''
                    );
                if preceded_by_sep && raw_bytes[i] == b'o' && raw_bytes[i + 1] == b'n' {
                    let mut j = i + 2;
                    while j < raw_bytes.len() && raw_bytes[j].is_ascii_alphabetic() {
                        j += 1;
                    }
                    let mut k = j;
                    while k < raw_bytes.len() && raw_bytes[k].is_ascii_whitespace() {
                        k += 1;
                    }
                    if j > i + 2 && k < raw_bytes.len() && raw_bytes[k] == b'=' {
                        return Err(RegistryError::UnsafeSvgIcon);
                    }
                }
                i += 1;
            }
        }
        _ => {
            return Err(RegistryError::InvalidMetadata(format!(
                "unsupported icon mime '{mime}'"
            )));
        }
    }
    Ok(hex::encode(blake3_hash(b"penumbra2-asset-icon-v1", bytes)))
}

/// Generate a crisp Penumbra-style monochrome/accent SVG monogram icon when a creator doesn't upload one.
pub fn generate_monogram_svg(symbol: &str, accent_hex: &str) -> Vec<u8> {
    let clean: String = symbol
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(3)
        .collect::<String>()
        .to_uppercase();
    let label = if clean.is_empty() { "TOK" } else { &clean };
    let safe_accent = if accent_hex.len() == 7
        && accent_hex.starts_with('#')
        && accent_hex[1..].chars().all(|c| c.is_ascii_hexdigit())
    {
        accent_hex
    } else {
        "#53aea8"
    };
    format!(
        "<svg xmlns='http://www.w3.org/2000/svg' viewBox='0 0 64 64'>\
         <rect width='64' height='64' rx='32' fill='#141414'/>\
         <rect x='2' y='2' width='60' height='60' rx='30' fill='none' stroke='{safe_accent}' stroke-width='2.5'/>\
         <text x='32' y='38' text-anchor='middle' font-family='monospace' font-size='18' font-weight='700' fill='#fafafa'>{label}</text>\
         </svg>"
    )
    .into_bytes()
}

impl OnChainRegistry {
    /// Initialize the on-chain registry seeded with Penumbra's canonical core & bridge assets.
    pub fn with_canonical_genesis(chain_id: impl Into<String>) -> Self {
        let mut reg = Self {
            chain_id: chain_id.into(),
            version: 0,
            assets: BTreeMap::new(),
            icons: BTreeMap::new(),
        };

        let canonical_seeds: Vec<(&str, &str, &str, u8, &str, AssetOrigin, &str)> = vec![
            (
                "upenumbra",
                "UM",
                "Penumbra",
                6,
                "Native staking, gas, and escrow collateral asset of Penumbra.",
                AssetOrigin::Native,
                "#f49c43",
            ),
            (
                "opZEC",
                "opZEC",
                "Orchard Penumbra Zcash",
                8,
                "1:1 Zcash Orchard asset backed by Penumbra Quantum-Recoverable 67-of-100 FROST custody.",
                AssetOrigin::FrostEscrow {
                    chain_tag: "zcash-orchard".into(),
                },
                "#e8c127",
            ),
            (
                "pBTC",
                "pBTC",
                "Shielded Bitcoin",
                8,
                "1:1 Bitcoin Taproot (BIP-341) asset backed by Penumbra stake-weighted 67-of-100 FROST custody.",
                AssetOrigin::FrostEscrow {
                    chain_tag: "bitcoin-taproot".into(),
                },
                "#ba4d14",
            ),
            (
                "transfer/channel-2/uusdc",
                "USDC",
                "USD Coin",
                6,
                "Bridged USDC via IBC v2 EVM light-client bridge (Ethereum / Base / Arbitrum).",
                AssetOrigin::IbcV2Evm {
                    evm_chain_id: 1,
                    contract: "0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48".into(),
                },
                "#53aea8",
            ),
            (
                "ibcv2/1/eth",
                "ETH",
                "Ether",
                18,
                "Bridged Ether via IBC v2 Ethereum/Base/Arbitrum light-client bridge.",
                AssetOrigin::IbcV2Evm {
                    evm_chain_id: 11_155_111,
                    contract: "0x0000000000000000000000000000000000000000".into(),
                },
                "#a3a3a3",
            ),
            (
                "ibcv2/97/bnb",
                "BNB",
                "BNB",
                18,
                "Bridged BNB via IBC v2 BNB Smart Chain (BSC Testnet) bridge.",
                AssetOrigin::IbcV2Evm {
                    evm_chain_id: 97,
                    contract: "0x0000000000000000000000000000000000000000".into(),
                },
                "#f3ba2f",
            ),
        ];

        for (base, symbol, name, decimals, desc, origin, accent) in canonical_seeds {
            let asset_id = hex::encode(asset_id_from_denom(base));
            let svg = generate_monogram_svg(symbol, accent);
            let icon_hash = validate_and_hash_icon("image/svg+xml", &svg).ok();
            if let Some(ref h) = icon_hash {
                reg.icons.insert(
                    h.clone(),
                    VerifiedIconBlob {
                        mime: "image/svg+xml".to_string(),
                        bytes: svg,
                    },
                );
            }
            reg.assets.insert(
                asset_id.clone(),
                OnChainAssetMetadata {
                    asset_id,
                    base: base.to_string(),
                    display: symbol.to_lowercase(),
                    symbol: symbol.to_string(),
                    name: name.to_string(),
                    decimals,
                    description: desc.to_string(),
                    tier: AssetTier::Canonical,
                    origin,
                    icon_hash,
                    icon_mime: Some("image/svg+xml".to_string()),
                    launch_zoda_root: None,
                    registered_height: 0,
                },
            );
            reg.version += 1;
        }
        reg
    }

    /// Automatically register a newly fair-launched TokenFactory coin on-chain.
    /// Enforces reserved-ticker spoof protection, concise state bounds, and hash-pinned icon integrity.
    #[allow(clippy::too_many_arguments)]
    pub fn register_token_factory_asset(
        &mut self,
        token_id: &str,
        asset_id: &str,
        symbol: &str,
        name: &str,
        description: &str,
        icon: Option<(&str, Vec<u8>)>,
        launch_zoda_root: Option<String>,
        height: u64,
    ) -> Result<OnChainAssetMetadata, RegistryError> {
        let sym = symbol.trim().to_uppercase();
        let clean_name = name.trim().to_string();
        if sym.is_empty()
            || sym.len() > 12
            || !sym.chars().all(|c| c.is_ascii_alphanumeric())
        {
            return Err(RegistryError::InvalidMetadata(
                "symbol must be 1..=12 ASCII alphanumeric characters".into(),
            ));
        }
        if clean_name.is_empty()
            || clean_name.len() > 32
            || clean_name.chars().any(|c| c.is_control())
        {
            return Err(RegistryError::InvalidMetadata(
                "name must be 1..=32 printable characters".into(),
            ));
        }
        if RESERVED_TICKERS.contains(&sym.as_str()) {
            return Err(RegistryError::ReservedTicker(sym));
        }
        let clean_desc: String = description
            .trim()
            .chars()
            .filter(|c| !c.is_control())
            .take(140)
            .collect();

        let (mime, bytes) = match icon {
            Some((m, b)) if !b.is_empty() => (m.to_string(), b),
            _ => ("image/svg+xml".to_string(), generate_monogram_svg(&sym, "#53aea8")),
        };
        let icon_hash = validate_and_hash_icon(&mime, &bytes)?;
        self.icons.insert(
            icon_hash.clone(),
            VerifiedIconBlob {
                mime: mime.clone(),
                bytes,
            },
        );

        let entry = OnChainAssetMetadata {
            asset_id: asset_id.to_string(),
            base: format!("tf/{token_id}/{sym}"),
            display: sym.to_lowercase(),
            symbol: sym,
            name: clean_name,
            decimals: 6,
            description: clean_desc,
            tier: AssetTier::Community,
            origin: AssetOrigin::TokenFactory {
                token_id: token_id.to_string(),
            },
            icon_hash: Some(icon_hash),
            icon_mime: Some(mime),
            launch_zoda_root,
            registered_height: height,
        };
        self.assets.insert(asset_id.to_string(), entry.clone());
        self.version += 1;
        Ok(entry)
    }

    /// Promote a graduated or curated TokenFactory asset from `Community` -> `Verified`.
    pub fn promote_to_verified(&mut self, asset_id: &str) -> Result<OnChainAssetMetadata, RegistryError> {
        let entry = self
            .assets
            .get_mut(asset_id)
            .ok_or_else(|| RegistryError::AssetNotFound(asset_id.to_string()))?;
        if entry.tier == AssetTier::Community {
            entry.tier = AssetTier::Verified;
            self.version += 1;
        }
        Ok(entry.clone())
    }

    /// Fetch a content-addressed icon blob and re-verify `BLAKE3(bytes) == icon_hash` before serving!
    pub fn get_verified_icon(&self, icon_hash: &str) -> Option<&VerifiedIconBlob> {
        let blob = self.icons.get(icon_hash)?;
        let recomputed = hex::encode(blake3_hash(b"penumbra2-asset-icon-v1", &blob.bytes));
        if recomputed == icon_hash {
            Some(blob)
        } else {
            None
        }
    }

    /// Export the complete unified `/registry.json` snapshot ordered Canonical -> Verified -> Community.
    pub fn snapshot(&self) -> OnChainRegistrySnapshot {
        let mut list: Vec<OnChainAssetMetadata> = self.assets.values().cloned().collect();
        list.sort_by_key(|a| match a.tier {
            AssetTier::Canonical => (0u8, a.registered_height, a.symbol.clone()),
            AssetTier::Verified => (1u8, a.registered_height, a.symbol.clone()),
            AssetTier::Community => (2u8, a.registered_height, a.symbol.clone()),
        });
        OnChainRegistrySnapshot {
            chain_id: self.chain_id.clone(),
            registry_version: self.version,
            total_assets: list.len(),
            reserved_tickers: RESERVED_TICKERS.iter().map(|s| (*s).to_string()).collect(),
            assets: list,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_onchain_registry_canonical_anti_spoof_icon_pinning_and_graduation() {
        let mut reg = OnChainRegistry::with_canonical_genesis("penumbra-1");
        assert_eq!(reg.assets.len(), 6); // UM, opZEC, pBTC, USDC, ETH, BNB

        // 1. Spoofing reserved canonical tickers (USDC / opZEC / bpZEC / UM / BTC) MUST fail closed!
        for spoof in ["USDC", "opZEC", "bpZEC", "um", "BTC"] {
            assert!(matches!(
                reg.register_token_factory_asset(
                    "tok1",
                    "asset1",
                    spoof,
                    "Fake Asset",
                    "scam",
                    None,
                    None,
                    10
                ),
                Err(RegistryError::ReservedTicker(_))
            ));
        }

        // 2. Malicious SVG containing <script> MUST fail closed!
        assert!(matches!(
            reg.register_token_factory_asset(
                "tok2",
                "asset2",
                "CATS",
                "Privacy Cats",
                "cute",
                Some(("image/svg+xml", b"<svg><script>alert(1)</script></svg>".to_vec())),
                None,
                11
            ),
            Err(RegistryError::UnsafeSvgIcon)
        ));

        // 3. Valid TokenFactory launch auto-registers as Community with BLAKE3-pinned icon!
        let meta = reg
            .register_token_factory_asset(
                "tok3",
                "asset3",
                "ZPOKER",
                "ZK Poker Guild",
                "Shielded poker guild with keyless treasury",
                None,
                Some("zoda_root_abc".into()),
                12,
            )
            .unwrap();
        assert_eq!(meta.tier, AssetTier::Community);
        let icon_hash = meta.icon_hash.as_deref().unwrap();
        let blob = reg.get_verified_icon(icon_hash).unwrap();
        assert_eq!(blob.mime, "image/svg+xml");

        // 4. Bonding-curve graduation promotes Community -> Verified!
        let promoted = reg.promote_to_verified("asset3").unwrap();
        assert_eq!(promoted.tier, AssetTier::Verified);
        assert_eq!(reg.snapshot().total_assets, 7);
    }
}
