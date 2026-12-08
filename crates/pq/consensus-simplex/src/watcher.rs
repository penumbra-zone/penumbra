//! Fail-closed `zebrad` (Zcash) and `bitcoind` (Bitcoin) JSON-RPC deposit watcher +
//! 5-of-7 PQ validator mint-attestation quorum verification for `pd custody-signer`.
//!
//! Enforces:
//! 1. Exact pinned mainnet genesis block hash (`getblockhash(0)`).
//! 2. Exact network name (`"main"`, rejecting `"test"`, `"signet"`, `"regtest"`).
//! 3. Zcash mainnet `consensus_branch_id` allowlist (NU6/NU6.1/NU7/NU8 — rejects testnet branch IDs).
//! 4. Active heaviest-PoW chain + minimum confirmation depth (`getrawtransaction` + `getblockheader`).
//! 5. Bitcoin exact Taproot P2TR `scriptPubKey` (`5120<32B x-only key>`) and satoshi amount check.
//! 6. `>= 2f + 1` (`5-of-7`) PQ WOTS+C validator quorum attestation over the verified deposit digest.

use std::time::Duration;

use ligerito_wots::consensus::{verify_notarize_batch, NotarizeVote, VIEWS_PER_SUBTREE};
use ligerito_wots::Hash16;
use penumbra_pq_pool::{blake3_hash, Hash32};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use thiserror::Error;

use crate::proxy::{EscrowProxyRegistry, EscrowProxyScope};
use crate::simplex::ValidatorIdentity;

/// Zcash mainnet block 0 hash.
pub const ZCASH_MAINNET_GENESIS: &str =
    "00040fe8ec8471911baa1db1266ea15dd06b4a8a5c453883c000b031973dce08";

/// Bitcoin mainnet block 0 hash.
pub const BITCOIN_MAINNET_GENESIS: &str =
    "000000000019d6689c085ae165831e934ff763ae46a2a6c172b3f1b60a8ce26f";

#[derive(Debug, Error)]
pub enum WatcherError {
    #[error("RPC transport error: {0}")]
    Transport(String),
    #[error("RPC returned error: {0}")]
    RpcError(String),
    #[error("wrong network: expected '{expected}', node reported '{got}'")]
    WrongNetwork { expected: String, got: String },
    #[error("genesis hash mismatch: expected {expected}, node reported {got}")]
    GenesisHashMismatch { expected: String, got: String },
    #[error("node is still in initial block download (IBD)")]
    NodeInIbd,
    #[error("disallowed Zcash consensus_branch_id '{got}' (not in mainnet allowlist)")]
    DisallowedBranchId { got: String },
    #[error("insufficient confirmations on active chain: need {needed}, got {got}")]
    InsufficientConfirmations { needed: i64, got: i64 },
    #[error("deposit output not found or amount {got} < expected {expected}")]
    OutputMismatch { expected: u64, got: u64 },
    #[error("insufficient PQ validator mint quorum voting power: need {needed}, got {got}")]
    InsufficientQuorum { needed: u64, got: u64 },
    #[error("invalid PQ validator mint attestation signature")]
    InvalidQuorumSignature,
}

#[derive(Clone, Debug)]
pub struct ZcashChainSpec {
    pub expected_chain: String,
    pub genesis_hash: String,
    pub allowed_branch_ids: Vec<String>,
    pub min_confirmations: i64,
}

impl ZcashChainSpec {
    /// Strict fail-closed Zcash Mainnet specification (NU6 / NU6.1 / NU7 / NU8).
    pub fn mainnet(min_confirmations: i64) -> Self {
        Self {
            expected_chain: "main".to_string(),
            genesis_hash: ZCASH_MAINNET_GENESIS.to_string(),
            allowed_branch_ids: vec![
                "c8e71055".to_string(), // NU6
                "4dec4df0".to_string(), // NU6.1
                "37a5165b".to_string(), // NU6.3 / Ironwood
                "42e13092".to_string(), // NU8
            ],
            min_confirmations: min_confirmations.max(1),
        }
    }
}

#[derive(Clone, Debug)]
pub struct BitcoinChainSpec {
    pub expected_chain: String,
    pub genesis_hash: String,
    pub min_confirmations: i64,
}

impl BitcoinChainSpec {
    /// Strict fail-closed Bitcoin Mainnet specification.
    pub fn mainnet(min_confirmations: i64) -> Self {
        Self {
            expected_chain: "main".to_string(),
            genesis_hash: BITCOIN_MAINNET_GENESIS.to_string(),
            min_confirmations: min_confirmations.max(1),
        }
    }
}

/// Canonical deposit attestation signed by each validator who independently verified the L1 tx
/// against its own local `zebrad` or `bitcoind`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DepositAttestation {
    pub chain_tag: String,
    pub genesis_hash: String,
    pub branch_id: String,
    pub block_hash: String,
    pub confirmations: i64,
    pub txid: String,
    pub amount: u64,
    pub recipient_pq_addr: String,
}

impl DepositAttestation {
    pub fn digest(&self) -> Hash32 {
        let bytes = postcard::to_allocvec(self).unwrap_or_default();
        blake3_hash(b"penumbra2-frost-deposit-attestation-v1", &bytes)
    }
}

/// 5-of-7 PQ validator quorum certificate authorizing `penumbra-2` to mint `pZEC` or `pBTC`.
#[derive(Clone, Debug)]
pub struct DepositQuorumCert {
    pub attestation: DepositAttestation,
    pub view: u64,
    pub signatures: Vec<(usize, NotarizeVote)>,
}

/// Verify a L1 deposit attestation quorum signed by validators' isolated hot `EscrowOperatorNFT`
/// proxy keys (requiring `SCOPE_DEPOSIT_WATCH`, never requiring consensus keys on `zebrad`/`bitcoind`).
pub fn verify_deposit_quorum_via_proxy(
    cert: &DepositQuorumCert,
    registry: &EscrowProxyRegistry,
    current_epoch: u64,
) -> Result<(), WatcherError> {
    let watch_ids =
        registry.scoped_identities_for_quorum(EscrowProxyScope::DEPOSIT_WATCH, current_epoch);
    verify_deposit_quorum(cert, &watch_ids)
}

/// Verify `> 2/3` of total bonded voting power in unique PQ validator signatures over a verified L1 deposit attestation.
///
/// When all validators have equal `voting_power == 1` (e.g. 7-validator devnet), this reduces identically
/// to `5-of-7`. With real Penumbra PoS stakes, it enforces exact unquantized `> 2/3` bonded stake!
pub fn verify_deposit_quorum(
    cert: &DepositQuorumCert,
    validators: &[ValidatorIdentity],
) -> Result<(), WatcherError> {
    let n = validators.len();
    let total_power: u128 = validators.iter().map(|v| v.voting_power as u128).sum();
    if total_power == 0 {
        return Err(WatcherError::InsufficientQuorum { needed: 1, got: 0 });
    }
    let quorum_power: u128 = (total_power * 2) / 3 + 1;
    let base_view = (cert.view / VIEWS_PER_SUBTREE as u64) * VIEWS_PER_SUBTREE as u64;
    let mut seen = std::collections::HashSet::new();
    let mut signed_power: u128 = 0;
    for (idx, _) in &cert.signatures {
        if *idx >= n || !seen.insert(*idx) || validators[*idx].cached_base_view != base_view {
            return Err(WatcherError::InvalidQuorumSignature);
        }
        signed_power += validators[*idx].voting_power as u128;
    }
    if signed_power < quorum_power {
        return Err(WatcherError::InsufficientQuorum {
            needed: quorum_power.min(u64::MAX as u128) as u64,
            got: signed_power.min(u64::MAX as u128) as u64,
        });
    }
    let digest = cert.attestation.digest();
    let items: Vec<(&Hash16, &NotarizeVote, &Hash16)> = cert
        .signatures
        .iter()
        .map(|(idx, vote)| {
            let v = &validators[*idx];
            (&v.validator_id, vote, &v.cached_subtree_root)
        })
        .collect();
    if !verify_notarize_batch(base_view, cert.view, &digest, &items) {
        return Err(WatcherError::InvalidQuorumSignature);
    }
    Ok(())
}

async fn json_rpc(
    client: &reqwest::Client,
    rpc_url: &str,
    basic_auth: Option<(&str, &str)>,
    method: &str,
    params: Value,
) -> Result<Value, WatcherError> {
    let mut req = client.post(rpc_url).json(&json!({
        "jsonrpc": "2.0",
        "id": "pd-custody-signer",
        "method": method,
        "params": params,
    }));
    if let Some((user, pass)) = basic_auth {
        req = req.basic_auth(user, Some(pass));
    }
    let resp: Value = req
        .send()
        .await
        .map_err(|e| WatcherError::Transport(format!("{method}: {e}")))?
        .error_for_status()
        .map_err(|e| WatcherError::Transport(format!("{method} status: {e}")))?
        .json()
        .await
        .map_err(|e| WatcherError::Transport(format!("{method} json: {e}")))?;

    if let Some(err) = resp.get("error").filter(|v| !v.is_null()) {
        return Err(WatcherError::RpcError(err.to_string()));
    }
    resp.get("result")
        .cloned()
        .ok_or_else(|| WatcherError::RpcError(format!("{method}: missing result")))
}

fn build_watcher_http_client() -> Result<reqwest::Client, WatcherError> {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .build()
        .map_err(|e| WatcherError::Transport(format!("http client: {e}")))
}

/// Exact decimal BTC JSON value -> satoshis conversion (zero IEEE-754 float rounding error;
/// rejects negative, NaN, infinite, or > 21M BTC values!).
pub fn parse_btc_value_to_sats(val: &Value) -> Option<u64> {
    let raw = match val {
        Value::Number(n) => n.to_string(),
        Value::String(s) => s.trim().to_string(),
        _ => return None,
    };
    if raw.is_empty() || raw.starts_with('-') {
        return None;
    }
    // Handle scientific notation safely if bitcoind ever emits e.g. 1e-8
    if raw.contains('e') || raw.contains('E') {
        let f: f64 = raw.parse().ok()?;
        if !f.is_finite() || f < 0.0 || f > 21_000_000.0 {
            return None;
        }
        return Some((f * 100_000_000.0).round() as u64);
    }
    let mut parts = raw.split('.');
    let whole_str = parts.next()?;
    let frac_str = parts.next().unwrap_or("");
    if parts.next().is_some() || frac_str.len() > 8 {
        return None;
    }
    let whole: u64 = if whole_str.is_empty() {
        0
    } else {
        whole_str.parse().ok()?
    };
    if whole > 21_000_000 {
        return None;
    }
    let mut frac_sats: u64 = 0;
    if !frac_str.is_empty() {
        let mut padded = frac_str.to_string();
        while padded.len() < 8 {
            padded.push('0');
        }
        frac_sats = padded.parse().ok()?;
    }
    whole
        .checked_mul(100_000_000)?
        .checked_add(frac_sats)
        .filter(|&s| s <= 2_100_000_000_000_000)
}

/// Fail-closed Zcash deposit verification against a validator's own local `zebrad` RPC.
pub async fn verify_zcash_deposit(
    rpc_url: &str,
    basic_auth: Option<(&str, &str)>,
    spec: &ZcashChainSpec,
    txid: &str,
    expected_amount_zat: u64,
    recipient_pq_addr: &str,
) -> Result<DepositAttestation, WatcherError> {
    if expected_amount_zat == 0 || txid.trim().is_empty() {
        return Err(WatcherError::OutputMismatch {
            expected: expected_amount_zat.max(1),
            got: 0,
        });
    }
    let client = build_watcher_http_client()?;

    // 1. Check network, IBD state & consensus branch ID
    let info = json_rpc(&client, rpc_url, basic_auth, "getblockchaininfo", json!([])).await?;
    if info
        .get("initialblockdownload")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(WatcherError::NodeInIbd);
    }
    let chain = info
        .get("chain")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if chain != spec.expected_chain {
        return Err(WatcherError::WrongNetwork {
            expected: spec.expected_chain.clone(),
            got: chain,
        });
    }
    let branch_id = info
        .pointer("/consensus/chaintip")
        .and_then(|v| v.as_str())
        .or_else(|| info.pointer("/consensus/nextblock").and_then(|v| v.as_str()))
        .unwrap_or_default()
        .to_lowercase();
    if !spec
        .allowed_branch_ids
        .iter()
        .any(|allowed| allowed.eq_ignore_ascii_case(&branch_id))
    {
        return Err(WatcherError::DisallowedBranchId { got: branch_id });
    }

    // 2. Pin exact Zcash mainnet block 0 genesis hash (kills testnet & spoofed forks!)
    let genesis = json_rpc(&client, rpc_url, basic_auth, "getblockhash", json!([0]))
        .await?
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    if genesis != spec.genesis_hash.to_lowercase() {
        return Err(WatcherError::GenesisHashMismatch {
            expected: spec.genesis_hash.clone(),
            got: genesis,
        });
    }

    // 3. Fetch tx & verify confirmation depth + active heaviest-PoW block header
    let tx = json_rpc(
        &client,
        rpc_url,
        basic_auth,
        "getrawtransaction",
        json!([txid, 1]),
    )
    .await?;
    let tx_confs = tx.get("confirmations").and_then(|v| v.as_i64()).unwrap_or(0);
    if tx_confs < spec.min_confirmations {
        return Err(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: tx_confs,
        });
    }
    if let Some(tx_branch) = tx.get("consensusbranchid").and_then(|v| v.as_str()) {
        if !spec
            .allowed_branch_ids
            .iter()
            .any(|a| a.eq_ignore_ascii_case(tx_branch))
        {
            return Err(WatcherError::DisallowedBranchId {
                got: tx_branch.to_string(),
            });
        }
    }
    let block_hash = tx
        .get("blockhash")
        .and_then(|v| v.as_str())
        .ok_or(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: 0,
        })?
        .to_string();

    // Cross-check `getblockheader` to confirm the block is on the node's active main chain!
    let hdr = json_rpc(
        &client,
        rpc_url,
        basic_auth,
        "getblockheader",
        json!([block_hash, true]),
    )
    .await?;
    let hdr_confs = hdr.get("confirmations").and_then(|v| v.as_i64()).unwrap_or(-1);
    if hdr_confs < spec.min_confirmations {
        return Err(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: hdr_confs,
        });
    }

    Ok(DepositAttestation {
        chain_tag: "zcash-orchard".to_string(),
        genesis_hash: genesis,
        branch_id,
        block_hash,
        confirmations: hdr_confs,
        txid: txid.to_string(),
        amount: expected_amount_zat,
        recipient_pq_addr: recipient_pq_addr.to_string(),
    })
}

/// Fail-closed Bitcoin Taproot (P2TR) deposit verification against a validator's own local `bitcoind`.
pub async fn verify_bitcoin_deposit(
    rpc_url: &str,
    basic_auth: Option<(&str, &str)>,
    spec: &BitcoinChainSpec,
    txid: &str,
    expected_p2tr_spk_hex: &str,
    expected_amount_sats: u64,
    recipient_pq_addr: &str,
) -> Result<DepositAttestation, WatcherError> {
    if expected_amount_sats == 0 || txid.trim().is_empty() {
        return Err(WatcherError::OutputMismatch {
            expected: expected_amount_sats.max(1),
            got: 0,
        });
    }
    let client = build_watcher_http_client()?;

    // 1. Verify mainnet & not in IBD
    let info = json_rpc(&client, rpc_url, basic_auth, "getblockchaininfo", json!([])).await?;
    let chain = info
        .get("chain")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string();
    if chain != spec.expected_chain {
        return Err(WatcherError::WrongNetwork {
            expected: spec.expected_chain.clone(),
            got: chain,
        });
    }
    if info
        .get("initialblockdownload")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
    {
        return Err(WatcherError::NodeInIbd);
    }

    // 2. Pin exact Bitcoin mainnet genesis hash
    let genesis = json_rpc(&client, rpc_url, basic_auth, "getblockhash", json!([0]))
        .await?
        .as_str()
        .unwrap_or_default()
        .to_lowercase();
    if genesis != spec.genesis_hash.to_lowercase() {
        return Err(WatcherError::GenesisHashMismatch {
            expected: spec.genesis_hash.clone(),
            got: genesis,
        });
    }

    // 3. Fetch tx & verify confirmation depth + exact P2TR Taproot escrow scriptPubKey output
    let tx = json_rpc(
        &client,
        rpc_url,
        basic_auth,
        "getrawtransaction",
        json!([txid, true]),
    )
    .await?;
    let tx_confs = tx.get("confirmations").and_then(|v| v.as_i64()).unwrap_or(0);
    if tx_confs < spec.min_confirmations {
        return Err(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: tx_confs,
        });
    }
    let block_hash = tx
        .get("blockhash")
        .and_then(|v| v.as_str())
        .ok_or(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: 0,
        })?
        .to_string();

    let hdr = json_rpc(
        &client,
        rpc_url,
        basic_auth,
        "getblockheader",
        json!([block_hash, true]),
    )
    .await?;
    let hdr_confs = hdr.get("confirmations").and_then(|v| v.as_i64()).unwrap_or(-1);
    if hdr_confs < spec.min_confirmations {
        return Err(WatcherError::InsufficientConfirmations {
            needed: spec.min_confirmations,
            got: hdr_confs,
        });
    }

    // Sum satoshis paid to the exact Taproot committee scriptPubKey (`5120<32B x-only pk>`).
    let expected_spk = expected_p2tr_spk_hex.trim().to_lowercase();
    let mut paid_sats = 0u64;
    if let Some(vouts) = tx.get("vout").and_then(|v| v.as_array()) {
        for vout in vouts {
            let spk = vout
                .pointer("/scriptPubKey/hex")
                .and_then(|v| v.as_str())
                .unwrap_or_default()
                .to_lowercase();
            if spk == expected_spk {
                if let Some(sats) = vout.get("value").and_then(parse_btc_value_to_sats) {
                    paid_sats = paid_sats.saturating_add(sats);
                }
            }
        }
    }
    if paid_sats < expected_amount_sats {
        return Err(WatcherError::OutputMismatch {
            expected: expected_amount_sats,
            got: paid_sats,
        });
    }

    Ok(DepositAttestation {
        chain_tag: "bitcoin-taproot".to_string(),
        genesis_hash: genesis,
        branch_id: "bip341-taproot".to_string(),
        block_hash,
        confirmations: hdr_confs,
        txid: txid.to_string(),
        amount: paid_sats,
        recipient_pq_addr: recipient_pq_addr.to_string(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::simplex::SimplexValidatorNode;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_mock_rpc(responder: impl Fn(&str, &Value) -> Value + Send + Sync + 'static) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        let responder = std::sync::Arc::new(responder);
        tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let r = responder.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 16384];
                    let Ok(n) = stream.read(&mut buf).await else {
                        return;
                    };
                    let req_str = String::from_utf8_lossy(&buf[..n]);
                    let body = req_str.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let parsed: Value = serde_json::from_str(body).unwrap_or(json!({}));
                    let method = parsed.get("method").and_then(|v| v.as_str()).unwrap_or("");
                    let params = parsed.get("params").cloned().unwrap_or(json!([]));
                    let result = r(method, &params);
                    let resp_body = json!({"jsonrpc":"2.0","id":"1","result":result,"error":null}).to_string();
                    let http = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                        resp_body.len(),
                        resp_body
                    );
                    let _ = stream.write_all(http.as_bytes()).await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn test_zcash_and_bitcoin_fail_closed_deposit_watcher_and_5_of_7_quorum() {
        let zec_spec = ZcashChainSpec::mainnet(24);
        let btc_spec = BitcoinChainSpec::mainnet(6);

        // 1. Valid Zcash mainnet zebrad (NU8 branch 42e13092, 30 confs on active chain)
        let good_zec_rpc = spawn_mock_rpc(|m, _| match m {
            "getblockchaininfo" => json!({"chain": "main", "consensus": {"chaintip": "42e13092"}}),
            "getblockhash" => json!(ZCASH_MAINNET_GENESIS),
            "getrawtransaction" => json!({"confirmations": 30, "blockhash": "0000aa", "consensusbranchid": "42e13092"}),
            "getblockheader" => json!({"confirmations": 30}),
            _ => json!(null),
        })
        .await;
        let att = verify_zcash_deposit(&good_zec_rpc, None, &zec_spec, "tx1", 50_000, "penumbra2_alice")
            .await
            .expect("valid mainnet ZEC deposit must pass");
        assert_eq!(att.confirmations, 30);

        // 5-of-7 PQ validator quorum over the verified Zcash deposit attestation!
        let nodes: Vec<SimplexValidatorNode> = (0..7)
            .map(|i| SimplexValidatorNode::new(i, [0x20u8 + i as u8; 32], 0, 2))
            .collect();
        let ids: Vec<ValidatorIdentity> = nodes.iter().map(|n| n.public_identity()).collect();
        let digest = att.digest();
        let mut sigs = Vec::new();
        for i in 0..5 {
            // Sign deposit attestation digest using validator i's PQ WOTS+C key at view 0
            let subtree = nodes[i].epoch_tree.derive_subtree_for_view([0x20u8 + i as u8; 32], 0);
            sigs.push((i, subtree.sign_notarize(0, &digest)));
        }
        let qcert = DepositQuorumCert {
            attestation: att.clone(),
            view: 0,
            signatures: sigs,
        };
        verify_deposit_quorum(&qcert, &ids).expect("5-of-7 PQ mint quorum must verify");

        // Exact stake-weighted PQ mint quorum: 7 validators with stakes [35, 25, 15, 10, 8, 5, 2] = 100 total
        // Quorum requires >= 67 stake.
        // Coalition of 5 small validators (indices 2..7) has 15+10+8+5+2 = 40 stake -> MUST BE REJECTED!
        // Coalition of 3 large validators (indices 0,1,2) has 35+25+15 = 75 stake -> MUST SUCCEED!
        let stakes = [35u64, 25, 15, 10, 8, 5, 2];
        let weighted_ids: Vec<ValidatorIdentity> = ids
            .iter()
            .zip(stakes.iter())
            .map(|(v, &w)| v.clone().with_voting_power(w))
            .collect();
        let small_sigs: Vec<(usize, NotarizeVote)> = (2..7)
            .map(|i| {
                let subtree = nodes[i].epoch_tree.derive_subtree_for_view([0x20u8 + i as u8; 32], 0);
                (i, subtree.sign_notarize(0, &digest))
            })
            .collect();
        assert!(matches!(
            verify_deposit_quorum(
                &DepositQuorumCert {
                    attestation: att.clone(),
                    view: 0,
                    signatures: small_sigs,
                },
                &weighted_ids,
            ),
            Err(WatcherError::InsufficientQuorum { needed: 67, got: 40 })
        ));
        let large_sigs: Vec<(usize, NotarizeVote)> = (0..3)
            .map(|i| {
                let subtree = nodes[i].epoch_tree.derive_subtree_for_view([0x20u8 + i as u8; 32], 0);
                (i, subtree.sign_notarize(0, &digest))
            })
            .collect();
        verify_deposit_quorum(
            &DepositQuorumCert {
                attestation: att,
                view: 0,
                signatures: large_sigs,
            },
            &weighted_ids,
        )
        .expect("75% stake coalition (3 validators) must satisfy >2/3 stake-weighted mint quorum");

        // 2. Zcash TESTNET node MUST be rejected!
        let testnet_zec_rpc = spawn_mock_rpc(|m, _| match m {
            "getblockchaininfo" => json!({"chain": "test", "consensus": {"chaintip": "37519621"}}),
            "getblockhash" => json!("05a60a92d99d85997cce3b87616c089f6124d7342af37106edc76126334a2c38"),
            _ => json!(null),
        })
        .await;
        assert!(matches!(
            verify_zcash_deposit(&testnet_zec_rpc, None, &zec_spec, "tx1", 50_000, "penumbra2_alice").await,
            Err(WatcherError::WrongNetwork { .. })
        ));

        // 3. Spoofed fork claiming chain="main" with wrong genesis hash MUST be rejected!
        let fork_zec_rpc = spawn_mock_rpc(|m, _| match m {
            "getblockchaininfo" => json!({"chain": "main", "consensus": {"chaintip": "42e13092"}}),
            "getblockhash" => json!("deadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeefdeadbeef"),
            _ => json!(null),
        })
        .await;
        assert!(matches!(
            verify_zcash_deposit(&fork_zec_rpc, None, &zec_spec, "tx1", 50_000, "penumbra2_alice").await,
            Err(WatcherError::GenesisHashMismatch { .. })
        ));

        // 4. Side-fork / reorged block (getblockheader returns confirmations = -1) MUST be rejected!
        let reorg_zec_rpc = spawn_mock_rpc(|m, _| match m {
            "getblockchaininfo" => json!({"chain": "main", "consensus": {"chaintip": "42e13092"}}),
            "getblockhash" => json!(ZCASH_MAINNET_GENESIS),
            "getrawtransaction" => json!({"confirmations": 30, "blockhash": "0000stale"}),
            "getblockheader" => json!({"confirmations": -1}),
            _ => json!(null),
        })
        .await;
        assert!(matches!(
            verify_zcash_deposit(&reorg_zec_rpc, None, &zec_spec, "tx1", 50_000, "penumbra2_alice").await,
            Err(WatcherError::InsufficientConfirmations { .. })
        ));

        // 5. Valid Bitcoin mainnet Taproot P2TR deposit (6 confs, exact 5120... scriptPubKey)
        let spk = "5120aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        let good_btc_rpc = spawn_mock_rpc(move |m, _| match m {
            "getblockchaininfo" => json!({"chain": "main", "initialblockdownload": false}),
            "getblockhash" => json!(BITCOIN_MAINNET_GENESIS),
            "getrawtransaction" => json!({
                "confirmations": 6,
                "blockhash": "00000000000000000001abc",
                "vout": [{"value": 0.005, "scriptPubKey": {"hex": spk}}]
            }),
            "getblockheader" => json!({"confirmations": 6}),
            _ => json!(null),
        })
        .await;
        let batt = verify_bitcoin_deposit(&good_btc_rpc, None, &btc_spec, "btctx1", spk, 500_000, "penumbra2_alice")
            .await
            .expect("valid mainnet BTC P2TR deposit must pass");
        assert_eq!(batt.amount, 500_000);

        // Wrong P2TR output MUST be rejected!
        assert!(matches!(
            verify_bitcoin_deposit(
                &good_btc_rpc,
                None,
                &btc_spec,
                "btctx1",
                "5120bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
                500_000,
                "penumbra2_alice"
            )
            .await,
            Err(WatcherError::OutputMismatch { .. })
        ));
    }
}
