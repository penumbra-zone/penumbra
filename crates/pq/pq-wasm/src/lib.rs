//! Browser WASM prover & zero-trust verifier for `penumbra-2` (`zafu-beta` & `penumbra-web`).

use std::collections::BTreeSet;

use penumbra_pq_pool::{
    asset_id_from_denom, auction_nft_asset_id, blake3_hash, delegation_asset_id,
    escrow_nft_asset_id, hex_decode_32, loan_offer_nft_asset_id, lpnft_closed_asset_id,
    lpnft_opened_asset_id, lpnft_withdrawn_asset_id, margin_position_nft_asset_id,
    syndicate_token_hash, unbonding_asset_id, verify_tx_independent, DaMemoTier, ExternalValueFlow,
    GovVoteWitness, MerklePath, PqAddress, PqEncryptedMemo, PqNote, PqSpendKey, PqSwapBody,
    PqTransaction, PqTransactionPlan, PqTxProver, SecurityProfile, SpendPlan,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WasmNoteDto {
    pub denom: String,
    /// Informational only: the value spent is the amount inside `note_hex`. JavaScript stores it as
    /// a double, so above 2^53 it arrives rounded (u64::MAX arrives as 1.8446744073709552e19); any
    /// number or decimal string is accepted.
    #[serde(deserialize_with = "lenient_u64")]
    pub amount: u64,
    pub position: u64,
    pub note_hex: String,
}

fn now_ms() -> f64 {
    #[cfg(target_arch = "wasm32")]
    {
        js_sys::Date::now()
    }
    #[cfg(not(target_arch = "wasm32"))]
    {
        0.0
    }
}

fn err_js(msg: impl std::fmt::Display) -> JsValue {
    JsValue::from_str(&msg.to_string())
}

fn encode_address(a: &PqAddress) -> String {
    a.to_penumbra2_string()
}

fn decode_address(s: &str) -> Result<PqAddress, JsValue> {
    if let Some(addr) = PqAddress::from_penumbra2_string(s) {
        return Ok(addr);
    }
    let raw = s.trim().strip_prefix("penumbra2_").unwrap_or(s.trim());
    let b = hex::decode(raw).map_err(err_js)?;
    PqAddress::from_bytes(&b).ok_or_else(|| err_js("invalid penumbra2 address"))
}

fn address_memo_key(addr: &PqAddress) -> [u8; 32] {
    blake3_hash(b"penumbra2-p2p-note-memo-v1", &addr.to_bytes())
}

#[derive(Serialize, Deserialize)]
struct EncryptedNotePayload {
    denom: String,
    note_hex: String,
}

fn encrypt_note_for_inbox(
    key: &[u8; 32],
    denom: &str,
    note: &PqNote,
) -> Result<String, JsValue> {
    let note_raw = postcard::to_allocvec(note).map_err(|e| err_js(format!("{e:?}")))?;
    let payload = serde_json::to_vec(&EncryptedNotePayload {
        denom: denom.to_string(),
        note_hex: hex::encode(note_raw),
    })
    .map_err(err_js)?;
    let cm = note.commitment();
    let memo = PqEncryptedMemo::encrypt(key, DaMemoTier::Standard512, &payload, &cm)
        .map_err(err_js)?;
    let bytes = postcard::to_allocvec(&memo).map_err(|e| err_js(format!("{e:?}")))?;
    Ok(hex::encode(bytes))
}

fn random_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

fn prover_for(qrom: bool) -> (PqTxProver, &'static str) {
    if qrom {
        (
            PqTxProver::with_profile(SecurityProfile::Qrom128),
            "Qrom128 (q=220)",
        )
    } else {
        (
            PqTxProver::with_profile(SecurityProfile::Classical100),
            "Classical100 (q=148)",
        )
    }
}

fn lenient_u64<'de, D: serde::Deserializer<'de>>(d: D) -> Result<u64, D::Error> {
    use serde::de::Error as _;
    match serde_json::Value::deserialize(d)? {
        serde_json::Value::Number(n) => Ok(n
            .as_u64()
            .or_else(|| n.as_f64().map(|f| if f <= 0.0 { 0 } else { f as u64 }))
            .unwrap_or(0)),
        serde_json::Value::String(s) => s.trim().parse().map_err(D::Error::custom),
        other => Err(D::Error::custom(format!("note amount: expected a number, got {other}"))),
    }
}

fn decode_note_dto(note_json: &str) -> Result<(WasmNoteDto, PqNote), JsValue> {
    let mut dto: WasmNoteDto = serde_json::from_str(note_json).map_err(err_js)?;
    let raw = hex::decode(&dto.note_hex).map_err(err_js)?;
    let note: PqNote = postcard::from_bytes(&raw).map_err(|e| err_js(format!("{e:?}")))?;
    dto.amount = note.amount;
    Ok((dto, note))
}

fn encode_note_dto(denom: &str, note: &PqNote, position: u64) -> Result<WasmNoteDto, JsValue> {
    let raw = postcard::to_allocvec(note).map_err(|e| err_js(format!("{e:?}")))?;
    Ok(WasmNoteDto {
        denom: denom.to_string(),
        amount: note.amount,
        position,
        note_hex: hex::encode(raw),
    })
}

/// Initialize or derive a `penumbra-2` PQ wallet (`seed_hex` empty => random 32-byte seed).
#[wasm_bindgen]
pub fn pq_init_wallet(seed_hex: &str) -> Result<String, JsValue> {
    let seed = if seed_hex.trim().is_empty() {
        random_32()
    } else {
        hex_decode_32(seed_hex.trim()).map_err(err_js)?
    };
    let sk = PqSpendKey::from_seed(seed);
    let a0 = sk.address(0);
    let addr = encode_address(&a0);
    serde_json::to_string(&serde_json::json!({
        "seed_hex": hex::encode(seed),
        "address": addr,
        "bech32m_address": a0.to_bech32m_string(),
        "ivk_hex": hex::encode(sk.ivk()),
    }))
    .map_err(err_js)
}

/// Deterministically derive a `penumbra-2` PQ wallet from a Zafu vault mnemonic / seed phrase.
#[wasm_bindgen]
pub fn pq_derive_wallet(secret_material: &str, account_index: u32) -> Result<String, JsValue> {
    let clean = secret_material.trim();
    if clean.is_empty() {
        return Err(err_js("secret material must not be empty"));
    }
    let mut h = blake3::Hasher::new();
    h.update(b"penumbra-2:zafu-pq-seed:v1");
    h.update(&account_index.to_le_bytes());
    h.update(clean.as_bytes());
    let seed: [u8; 32] = *h.finalize().as_bytes();
    let sk = PqSpendKey::from_seed(seed);
    let a0 = sk.address(0);
    let addr = encode_address(&a0);
    serde_json::to_string(&serde_json::json!({
        "seed_hex": hex::encode(seed),
        "address": addr,
        "bech32m_address": a0.to_bech32m_string(),
        "ivk_hex": hex::encode(sk.ivk()),
    }))
    .map_err(err_js)
}

/// Rebuild the note `pd` minted for a penumbra-1 migration withdrawal (consensus mint on the
/// migration channel), so the wallet can store and spend it. Mirrors the block driver exactly:
/// `rseed = BLAKE3-sponge("penumbra2-ibc-mint-rseed", "<channel>:<seq>:false:<amount>")`.
/// Fails unless the rebuilt commitment is a note to `receiver`.
#[wasm_bindgen]
pub fn pq_migration_note(receiver: &str, denom: &str, amount: u64, seq: u64, position: u64) -> Result<String, JsValue> {
    let addr = decode_address(receiver)?;
    let note = penumbra_pq_pool::pool::migration_note(seq, denom, amount, addr);
    let dto = encode_note_dto(denom, &note, position)?;
    serde_json::to_string(&dto).map_err(err_js)
}

/// Prove a `penumbra-1 -> penumbra-2` turnstile migration in browser WASM.
#[wasm_bindgen]
pub fn pq_prove_migrate(
    seed_hex: &str,
    asset: &str,
    amount: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let _ = (seed_hex, asset, amount, anchor_hex, epoch, qrom);
    Err(err_js(
        "public PoolMigrateIn is refused by penumbra-2 nodes: migrate by burning on penumbra-1 \
         with an Ics20Withdrawal on channel-18446744073709551615 to your penumbra2_ address",
    ))
}

/// Prove a `pZEC` (Orchard) or `pBTC` (Taproot) validator FROST custody mint in browser WASM.
#[wasm_bindgen]
pub fn pq_prove_frost_mint(
    seed_hex: &str,
    chain: &str,
    asset: &str,
    amount: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if amount == 0 {
        return Err(err_js("mint amount must be > 0"));
    }
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let asset_id = asset_id_from_denom(asset);
    let note = PqNote::new(asset_id, amount, sk.address(0), random_32());
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![],
        outputs: vec![note.clone()],
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::FrostBridgeMint {
            chain_tag: chain.to_string(),
            asset_id,
            amount,
            source_txid: random_32(),
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let note_dto = encode_note_dto(asset, &note, 0)?;

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "note": note_dto,
    }))
    .map_err(err_js)
}

/// Prove a shielded `penumbra-2` send (ONE Ligerito HVZK proof + 272 B per-note WOTS+C) in WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_send(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    to_addr: &str,
    amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let recipient = decode_address(to_addr)?;

    if amount == 0 {
        return Err(err_js("send amount must be > 0"));
    }
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js(format!(
            "insufficient note balance: have {}, need {}",
            spend_note.amount, total_needed
        )));
    }
    let change = spend_note.amount - total_needed;
    let out_to = PqNote::new(spend_note.asset_id, amount, recipient, random_32());
    let mut outputs = vec![out_to.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note.clone(),
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: if fee > 0 {
            vec![ExternalValueFlow::Fee {
                asset_id: spend_note.asset_id,
                amount: fee,
            }]
        } else {
            vec![]
        },
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let out_dto = encode_note_dto(&dto.denom, &out_to, 0)?;
    let is_self = recipient == sk.address(0);
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "wots_bytes": metrics.wots_bytes,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "is_self": is_self,
        "out_note": out_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove opening 1..=64 concentrated DEX LP positions in ONE ~20ms Ligerito HVZK proof in WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_lp_ladder(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    quote_asset: &str,
    amount: u64,
    levels: u32,
    start_price_bps: u64,
    step_bps: u64,
    fee_bps: u32,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if levels == 0 || levels > 64 {
        return Err(err_js("levels must be in 1..=64"));
    }
    if amount == 0 {
        return Err(err_js("ladder amount must be > 0"));
    }
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;

    let per_level = amount / (levels as u64);
    if per_level == 0 {
        return Err(err_js("amount must be >= levels"));
    }
    let deployed = per_level * (levels as u64);
    let total_needed = deployed
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js(format!(
            "insufficient note balance for lp-ladder: have {}, need {}",
            spend_note.amount, total_needed
        )));
    }
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let quote_id = asset_id_from_denom(quote_asset);
    let mut external_flows = Vec::with_capacity(levels as usize + 1);
    for i in 0..levels {
        let p = start_price_bps.saturating_add((i as u64).saturating_mul(step_bps));
        external_flows.push(ExternalValueFlow::DexPositionOpen {
            asset_1: spend_note.asset_id,
            asset_2: quote_id,
            r1: per_level,
            r2: 0,
            p,
            q: 10_000,
            fee_bps,
            nonce: random_32(),
        });
    }
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note.clone(),
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "levels": levels,
        "deployed": deployed,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove a shielded `penumbra-2` DEX batch swap in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_swap(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    to_asset: &str,
    amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    if amount == 0 {
        return Err(err_js("swap amount must be > 0"));
    }
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js(format!(
            "insufficient note balance for swap: have {}, need {}",
            spend_note.amount, total_needed
        )));
    }
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note.clone(),
            position: dto.position,
        }],
        outputs,
        swaps: vec![PqSwapBody {
            asset_1: spend_note.asset_id,
            asset_2: asset_id_from_denom(to_asset),
            delta_1_i: amount,
            delta_2_i: 0,
            swap_commitment: random_32(),
        }],
        external_flows: if fee > 0 {
            vec![ExternalValueFlow::Fee {
                asset_id: spend_note.asset_id,
                amount: fee,
            }]
        } else {
            vec![]
        },
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove a `pZEC` or `pBTC` FROST bridge burn/withdrawal in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_withdraw(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    chain: &str,
    dest_hex: &str,
    amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let dest = hex_decode_32(dest_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    if amount == 0 {
        return Err(err_js("withdrawal amount must be > 0"));
    }
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js(format!(
            "insufficient note balance for withdraw: have {}, need {}",
            spend_note.amount, total_needed
        )));
    }
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut flows = vec![ExternalValueFlow::FrostBridgeBurn {
        chain_tag: chain.to_string(),
        asset_id: spend_note.asset_id,
        amount,
        destination_addr_hash: dest,
    }];
    if fee > 0 {
        flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note.clone(),
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove a shielded `StakeDelegate` (liquid UM -> `udelegation_<validator>`) in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_delegate(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    validator_label: &str,
    amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if amount == 0 {
        return Err(err_js("delegate amount must be > 0"));
    }
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js("insufficient UM balance to delegate"));
    }

    let validator_id = blake3_hash(b"penumbra2-validator-id", validator_label.trim().as_bytes());
    let del_asset = delegation_asset_id(&validator_id);
    let del_note = PqNote::new(del_asset, amount, sk.address(0), random_32());
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![del_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::StakeDelegate {
        validator_id,
        um_asset_id: spend_note.asset_id,
        delegation_asset_id: del_asset,
        unbonded_amount: amount,
        delegation_amount: amount,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let del_denom = format!("udelegation_{}", validator_label.trim());
    let del_dto = encode_note_dto(&del_denom, &del_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "delegation_note": del_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove a zero-knowledge non-spending `GovernanceDelegatorVote` in browser WASM!
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_gov_vote(
    seed_hex: &str,
    delegation_note_json: &str,
    witness_hex: &str,
    validator_label: &str,
    proposal_id: u64,
    vote_choice: u8,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if vote_choice > 2 {
        return Err(err_js("vote_choice must be 0 (Abstain), 1 (Yes), or 2 (No)"));
    }
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (_dto, del_note) = decode_note_dto(delegation_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let validator_id = blake3_hash(b"penumbra2-validator-id", validator_label.trim().as_bytes());
    let vote_nullifier = sk.derive_gov_vote_nullifier(proposal_id, &del_note.commitment());
    let voting_power = del_note.amount;

    let gv = GovVoteWitness {
        proposal_id,
        vote_choice,
        validator_id,
        delegation_note: del_note,
        path,
    };
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![],
        outputs: vec![],
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::GovernanceDelegatorVote {
            proposal_id,
            vote_choice,
            validator_id,
            voting_power,
            vote_nullifier,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_votes(&plan, anchor, &[], &[gv], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "voting_power": voting_power,
        "vote_nullifier": hex::encode(vote_nullifier),
    }))
    .map_err(err_js)
}

/// Prove a zero-knowledge non-spending `ExternalValueFlow::LqtVote` in browser WASM!
/// Proves ownership of a real shielded UM / delUM note at `anchor_hex` with an epoch-scoped
/// nullifier (zero spending, zero unbonding, zero fake power!).
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_lqt_vote(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    validator_label: &str,
    epoch_index: u64,
    incentivized_asset_symbol: &str,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (_dto, del_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let validator_id = blake3_hash(b"penumbra2-validator-id", validator_label.trim().as_bytes());
    let lqt_scope_id = 0x4C51_5400_0000_0000u64 ^ epoch_index;
    let vote_nullifier = sk.derive_gov_vote_nullifier(lqt_scope_id, &del_note.commitment());
    let voting_power = del_note.amount;
    let incentivized_asset = asset_id_from_denom(incentivized_asset_symbol.trim());

    let gv = GovVoteWitness {
        proposal_id: lqt_scope_id,
        vote_choice: 1,
        validator_id,
        delegation_note: del_note,
        path,
    };
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![],
        outputs: vec![],
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::LqtVote {
            epoch_index,
            incentivized_asset,
            validator_id,
            voting_power,
            vote_nullifier,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_votes(&plan, anchor, &[], &[gv], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "voting_power": voting_power,
        "vote_nullifier": hex::encode(vote_nullifier),
    }))
    .map_err(err_js)
}

/// Prove `StakeUndelegate` (`udelegation_<val>` -> `unbonding_<val>_<epoch>`) in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_undelegate(
    seed_hex: &str,
    delegation_note_json: &str,
    witness_hex: &str,
    validator_label: &str,
    amount: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, del_note) = decode_note_dto(delegation_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    if amount == 0 || del_note.amount < amount {
        return Err(err_js("invalid undelegate amount"));
    }
    let validator_id = blake3_hash(b"penumbra2-validator-id", validator_label.trim().as_bytes());
    let unb_asset = unbonding_asset_id(&validator_id, epoch);
    let unb_note = PqNote::new(unb_asset, amount, sk.address(0), random_32());
    let change = del_note.amount - amount;
    let mut outputs = vec![unb_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(del_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: del_note.clone(),
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::StakeUndelegate {
            validator_id,
            delegation_asset_id: del_note.asset_id,
            unbonding_asset_id: unb_asset,
            delegation_amount: amount,
            unbonding_amount: amount,
            start_epoch: epoch,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let unb_dto = encode_note_dto(&format!("unbonding_{}_{}", validator_label.trim(), epoch), &unb_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "unbonding_note": unb_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `DexPositionClose` + `DexPositionWithdraw` + `DutchAuctionSchedule` helper bindings.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_dutch_auction(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    output_asset: &str,
    amount: u64,
    min_output: u64,
    max_output: u64,
    start_height: u64,
    end_height: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js("insufficient balance for Dutch auction"));
    }
    let auction_id = random_32();
    let auc_nft_id = auction_nft_asset_id(&auction_id);
    let auc_note = PqNote::new(auc_nft_id, 1, sk.address(0), random_32());
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![auc_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::DutchAuctionSchedule {
        auction_id,
        input_asset: spend_note.asset_id,
        output_asset: asset_id_from_denom(output_asset),
        input_amount: amount,
        min_output,
        max_output,
        start_height,
        end_height,
        auction_nft_id: auc_nft_id,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let auc_dto = encode_note_dto(&format!("auctionnft_{}", hex::encode(&auction_id[..8])), &auc_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "auction_id": hex::encode(auction_id),
        "auction_nft_note": auc_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `DexPositionClose` (burn `lpnft_opened` -> mint `lpnft_closed`) in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_position_close(
    seed_hex: &str,
    opened_nft_json: &str,
    witness_hex: &str,
    position_id_hex: &str,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let position_id = hex_decode_32(position_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, opened_note) = decode_note_dto(opened_nft_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let closed_id = lpnft_closed_asset_id(&position_id);
    let closed_note = PqNote::new(closed_id, 1, sk.address(0), random_32());
    let opened_id = lpnft_opened_asset_id(&position_id);
    if opened_note.asset_id != opened_id {
        return Err(err_js("note asset_id does not match lpnft_opened(position_id)"));
    }

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: opened_note,
            position: dto.position,
        }],
        outputs: vec![closed_note.clone()],
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::DexPositionClose {
            position_id,
            opened_lpnft_id: opened_id,
            closed_lpnft_id: closed_id,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let closed_dto = encode_note_dto(&format!("lpnft_closed_{}", hex::encode(&position_id[..8])), &closed_note, 0)?;

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "closed_nft_note": closed_dto,
    }))
    .map_err(err_js)
}

/// Prove `DexPositionWithdraw` (burn `lpnft_closed` -> mint reserves `r1`, `r2` + `lpnft_withdrawn`) in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_position_withdraw(
    seed_hex: &str,
    closed_nft_json: &str,
    witness_hex: &str,
    position_id_hex: &str,
    asset_1: &str,
    asset_2: &str,
    r1: u64,
    r2: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let position_id = hex_decode_32(position_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, closed_note) = decode_note_dto(closed_nft_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let closed_id = lpnft_closed_asset_id(&position_id);
    let wd_id = lpnft_withdrawn_asset_id(&position_id);
    let a1 = asset_id_from_denom(asset_1);
    let a2 = asset_id_from_denom(asset_2);

    let wd_note = PqNote::new(wd_id, 1, sk.address(0), random_32());
    let mut outputs = vec![wd_note.clone()];
    let mut out_dtos = vec![encode_note_dto(
        &format!("lpnft_withdrawn_{}", hex::encode(&position_id[..8])),
        &wd_note,
        0,
    )?];
    if r1 > 0 {
        let n1 = PqNote::new(a1, r1, sk.address(0), random_32());
        out_dtos.push(encode_note_dto(asset_1, &n1, 0)?);
        outputs.push(n1);
    }
    if r2 > 0 {
        let n2 = PqNote::new(a2, r2, sk.address(0), random_32());
        out_dtos.push(encode_note_dto(asset_2, &n2, 0)?);
        outputs.push(n2);
    }

    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: closed_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::DexPositionWithdraw {
            position_id,
            closed_lpnft_id: closed_id,
            withdrawn_lpnft_id: wd_id,
            asset_1: a1,
            asset_2: a2,
            r1,
            r2,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "outputs": out_dtos,
    }))
    .map_err(err_js)
}

/// Prove an outbound ICS-20 IBC v1 withdrawal directly from a `penumbra-2` PQ note in browser WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_ibc_withdraw(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    channel_id: &str,
    destination_address: &str,
    amount: u64,
    fee: u64,
    timeout_height: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if amount == 0 {
        return Err(err_js("IBC withdrawal amount must be > 0"));
    }
    let sk = PqSpendKey::from_seed(hex_decode_32(seed_hex.trim()).map_err(err_js)?);
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js(format!(
            "insufficient note balance for IBC withdrawal: have {}, need {}",
            spend_note.amount, total_needed
        )));
    }
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };
    let mut flows = vec![ExternalValueFlow::IbcV1Withdrawal {
        channel_id: channel_id.to_string(),
        denom: dto.denom.clone(),
        asset_id: spend_note.asset_id,
        amount,
        destination_address: destination_address.to_string(),
        return_address: sk.address(0).to_penumbra2_string(),
        timeout_revision_number: 1,
        timeout_height,
        timeout_timestamp: 0,
        memo: String::new(),
    }];
    if fee > 0 {
        flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::EscrowOpen` in browser WASM: spends a real shielded note
/// and mints a shielded `EscrowNFT` optionally pinned to a PolkaVM/zkVM `program_id`.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_escrow_open(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    amount: u64,
    party_b_pk_hex: &str,
    program_id_hex: &str,
    initial_state_hash_hex: &str,
    deadline_height: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let party_b_pk = hex_decode_32(party_b_pk_hex.trim()).map_err(err_js)?;
    let program_id = if program_id_hex.trim().is_empty() {
        [0u8; 32]
    } else {
        hex_decode_32(program_id_hex.trim()).map_err(err_js)?
    };
    let initial_state_hash = if initial_state_hash_hex.trim().is_empty() {
        [0u8; 32]
    } else {
        hex_decode_32(initial_state_hash_hex.trim()).map_err(err_js)?
    };
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if spend_note.amount < total_needed {
        return Err(err_js("insufficient shielded balance to fund escrow"));
    }

    let escrow_id = random_32();
    let nft_id = escrow_nft_asset_id(&escrow_id);
    let nft_note = PqNote::new(nft_id, 1, sk.address(0), random_32());
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![nft_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::EscrowOpen {
        escrow_id,
        asset_id: spend_note.asset_id,
        amount,
        party_a_pk: blake3_hash(b"party-pk", &sk.spend_tag()),
        party_b_pk,
        program_id,
        initial_state_hash,
        deadline_height,
        escrow_nft_id: nft_id,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let nft_dto = encode_note_dto(&format!("escrownft_{}", hex::encode(&escrow_id[..8])), &nft_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "escrow_id": hex::encode(escrow_id),
        "escrow_nft_note": nft_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::EscrowRelease` (0% P2P cooperative release or mutual split) in WASM.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_escrow_release(
    seed_hex: &str,
    escrow_nft_note_json: &str,
    witness_hex: &str,
    escrow_id_hex: &str,
    asset_denom: &str,
    party_a_addr: &str,
    party_a_payout: u64,
    party_b_addr: &str,
    party_b_payout: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let escrow_id = hex_decode_32(escrow_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, nft_note) = decode_note_dto(escrow_nft_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let asset_id = asset_id_from_denom(asset_denom);

    let mut outputs = Vec::new();
    let mut party_a_dto = None;
    let mut party_b_dto = None;
    if party_a_payout > 0 {
        let addr_a = PqAddress::from_penumbra2_string(party_a_addr.trim())
            .ok_or_else(|| err_js("invalid party_a penumbra2 address"))?;
        let n = PqNote::new(asset_id, party_a_payout, addr_a, random_32());
        party_a_dto = Some(encode_note_dto(asset_denom, &n, 0)?);
        outputs.push(n);
    }
    if party_b_payout > 0 {
        let addr_b = PqAddress::from_penumbra2_string(party_b_addr.trim())
            .ok_or_else(|| err_js("invalid party_b penumbra2 address"))?;
        let n = PqNote::new(asset_id, party_b_payout, addr_b, random_32());
        party_b_dto = Some(encode_note_dto(asset_denom, &n, 0)?);
        outputs.push(n);
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: nft_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::EscrowRelease {
            escrow_id,
            escrow_nft_id: escrow_nft_asset_id(&escrow_id),
            asset_id,
            party_a_payout,
            party_b_payout,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "party_a_note": party_a_dto,
        "party_b_note": party_b_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::EscrowZkSettle` in WASM (zero counterparty cooperation; settles
/// strictly against an on-chain verified PolkaVM + Ligerito HVZK proof!).
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_escrow_zk_settle(
    seed_hex: &str,
    escrow_id_hex: &str,
    asset_denom: &str,
    program_id_hex: &str,
    initial_state_hash_hex: &str,
    execution_trace_hash_hex: &str,
    verdict_proof_hash_hex: &str,
    party_a_addr: &str,
    party_a_payout: u64,
    party_b_addr: &str,
    party_b_payout: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let escrow_id = hex_decode_32(escrow_id_hex.trim()).map_err(err_js)?;
    let program_id = hex_decode_32(program_id_hex.trim()).map_err(err_js)?;
    let initial_state_hash = hex_decode_32(initial_state_hash_hex.trim()).map_err(err_js)?;
    let execution_trace_hash = hex_decode_32(execution_trace_hash_hex.trim()).map_err(err_js)?;
    let verdict_proof_hash = hex_decode_32(verdict_proof_hash_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let asset_id = asset_id_from_denom(asset_denom);

    let mut outputs = Vec::new();
    let mut party_a_dto = None;
    let mut party_b_dto = None;
    if party_a_payout > 0 {
        let addr_a = PqAddress::from_penumbra2_string(party_a_addr.trim())
            .ok_or_else(|| err_js("invalid party_a penumbra2 address"))?;
        let n = PqNote::new(asset_id, party_a_payout, addr_a, random_32());
        party_a_dto = Some(encode_note_dto(asset_denom, &n, 0)?);
        outputs.push(n);
    }
    if party_b_payout > 0 {
        let addr_b = PqAddress::from_penumbra2_string(party_b_addr.trim())
            .ok_or_else(|| err_js("invalid party_b penumbra2 address"))?;
        let n = PqNote::new(asset_id, party_b_payout, addr_b, random_32());
        party_b_dto = Some(encode_note_dto(asset_denom, &n, 0)?);
        outputs.push(n);
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![],
        outputs,
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::EscrowZkSettle {
            escrow_id,
            asset_id,
            program_id,
            initial_state_hash,
            execution_trace_hash,
            verdict_proof_hash,
            party_a_payout,
            party_b_payout,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "party_a_note": party_a_dto,
        "party_b_note": party_b_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::LoanOfferOpen` in browser WASM: spends real lender principal
/// and mints a shielded `LoanOfferNFT`.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_loan_offer_open(
    seed_hex: &str,
    note_json: &str,
    witness_hex: &str,
    amount: u64,
    apr_bps: u32,
    max_leverage_bps: u32,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, spend_note) = decode_note_dto(note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if amount == 0 || spend_note.amount < total_needed {
        return Err(err_js("insufficient shielded balance for lending offer"));
    }

    let offer_id = random_32();
    let nft_id = loan_offer_nft_asset_id(&offer_id);
    let nft_note = PqNote::new(nft_id, 1, sk.address(0), random_32());
    let change = spend_note.amount - total_needed;
    let mut outputs = vec![nft_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(spend_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::LoanOfferOpen {
        offer_id,
        asset_id: spend_note.asset_id,
        amount,
        apr_bps,
        max_leverage_bps,
        loan_offer_nft_id: nft_id,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: spend_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: spend_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let nft_dto = encode_note_dto(&format!("loannft_{}", hex::encode(&offer_id[..8])), &nft_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "offer_id": hex::encode(offer_id),
        "loan_offer_nft_note": nft_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::LoanOfferCancel` in browser WASM: burns `LoanOfferNFT` and returns
/// locked lender principal.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_loan_offer_cancel(
    seed_hex: &str,
    nft_note_json: &str,
    witness_hex: &str,
    offer_id_hex: &str,
    asset_denom: &str,
    refund_amount: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let offer_id = hex_decode_32(offer_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, nft_note) = decode_note_dto(nft_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let asset_id = asset_id_from_denom(asset_denom);
    let refund_note = PqNote::new(asset_id, refund_amount, sk.address(0), random_32());
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: nft_note,
            position: dto.position,
        }],
        outputs: vec![refund_note.clone()],
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::LoanOfferCancel {
            offer_id,
            loan_offer_nft_id: loan_offer_nft_asset_id(&offer_id),
            asset_id,
            refund_amount,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let refund_dto = encode_note_dto(asset_denom, &refund_note, 0)?;
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "refund_note": refund_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::MarginPositionOpen` in browser WASM: spends real collateral note,
/// reserves real lender offer principal, and mints a shielded `MarginPosNFT`.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_margin_open(
    seed_hex: &str,
    collateral_note_json: &str,
    witness_hex: &str,
    offer_id_hex: &str,
    collateral_amount: u64,
    borrow_asset_denom: &str,
    borrow_amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let offer_id = hex_decode_32(offer_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, col_note) = decode_note_dto(collateral_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = collateral_amount
        .checked_add(fee)
        .ok_or_else(|| err_js("collateral + fee overflow"))?;
    if collateral_amount == 0 || borrow_amount == 0 || col_note.amount < total_needed {
        return Err(err_js("insufficient shielded balance for margin collateral"));
    }

    let position_id = random_32();
    let nft_id = margin_position_nft_asset_id(&position_id);
    let nft_note = PqNote::new(nft_id, 1, sk.address(0), random_32());
    let change = col_note.amount - total_needed;
    let mut outputs = vec![nft_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(col_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::MarginPositionOpen {
        position_id,
        offer_id,
        collateral_asset_id: col_note.asset_id,
        collateral_amount,
        borrow_asset_id: asset_id_from_denom(borrow_asset_denom),
        borrow_amount,
        position_nft_id: nft_id,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: col_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: col_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let nft_dto = encode_note_dto(&format!("marginnft_{}", hex::encode(&position_id[..8])), &nft_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "position_id": hex::encode(position_id),
        "position_nft_note": nft_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::MarginPositionClose` in browser WASM: burns `MarginPosNFT` and
/// mints settled collateral payout back to the borrower's shielded wallet.
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_margin_close(
    seed_hex: &str,
    pos_nft_note_json: &str,
    witness_hex: &str,
    position_id_hex: &str,
    payout_asset_denom: &str,
    payout_amount: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let position_id = hex_decode_32(position_id_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, nft_note) = decode_note_dto(pos_nft_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let payout_asset_id = asset_id_from_denom(payout_asset_denom);

    let mut outputs = Vec::new();
    let mut payout_dto = None;
    if payout_amount > 0 {
        let pn = PqNote::new(payout_asset_id, payout_amount, sk.address(0), random_32());
        payout_dto = Some(encode_note_dto(payout_asset_denom, &pn, 0)?);
        outputs.push(pn);
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: nft_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows: vec![ExternalValueFlow::MarginPositionClose {
            position_id,
            position_nft_id: margin_position_nft_asset_id(&position_id),
            payout_asset_id,
            payout_amount,
        }],
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "payout_note": payout_dto,
    }))
    .map_err(err_js)
}

/// Prove `ExternalValueFlow::SyndicateSubscribe` in browser WASM: spends real shielded quote
/// asset into a Syndicate's keyless on-chain treasury and mints real shielded Syndicate shares!
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_syndicate_subscribe(
    seed_hex: &str,
    quote_note_json: &str,
    witness_hex: &str,
    token_id: &str,
    share_symbol: &str,
    quote_amount: u64,
    share_amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (dto, quote_note) = decode_note_dto(quote_note_json)?;
    let path_raw = hex::decode(witness_hex.trim()).map_err(err_js)?;
    let path: MerklePath = postcard::from_bytes(&path_raw).map_err(|e| err_js(format!("{e:?}")))?;
    let total_needed = quote_amount
        .checked_add(fee)
        .ok_or_else(|| err_js("quote + fee overflow"))?;
    if quote_amount == 0 || share_amount == 0 || quote_note.amount < total_needed {
        return Err(err_js("insufficient shielded balance for syndicate subscription"));
    }

    let token_id_hash = syndicate_token_hash(token_id);
    let share_denom = share_symbol.trim();
    let share_asset_id = asset_id_from_denom(share_denom);
    let share_note = PqNote::new(share_asset_id, share_amount, sk.address(0), random_32());
    let change = quote_note.amount - total_needed;
    let mut outputs = vec![share_note.clone()];
    let change_note = if change > 0 {
        let cn = PqNote::new(quote_note.asset_id, change, sk.address(0), random_32());
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let mut external_flows = vec![ExternalValueFlow::SyndicateSubscribe {
        token_id_hash,
        quote_asset_id: quote_note.asset_id,
        quote_amount,
        share_asset_id,
        share_amount,
    }];
    if fee > 0 {
        external_flows.push(ExternalValueFlow::Fee {
            asset_id: quote_note.asset_id,
            amount: fee,
        });
    }
    let plan = PqTransactionPlan {
        epoch,
        spends: vec![penumbra_pq_pool::SpendPlan {
            note: quote_note,
            position: dto.position,
        }],
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &[path], &sk)
        .map_err(err_js)?;
    let prove_ms = (now_ms() - t0).max(metrics.prove_ms);
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let share_dto = encode_note_dto(share_denom, &share_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&dto.denom, cn, 0)?),
        None => None,
    };
    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "token_id_hash": hex::encode(token_id_hash),
        "share_note": share_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Encrypt a `WasmNoteDto` into a 512-byte padded `PqEncryptedMemo` hex blob for `POST /submit_tx`.
/// Set `self_note = true` to encrypt under the wallet's private `ivk` (for cross-device change/swap
/// recovery) or `false` to encrypt for a peer's `PqAddress`.
#[wasm_bindgen]
pub fn pq_encrypt_note_memo(
    seed_hex: &str,
    denom: &str,
    note_json: &str,
    self_note: bool,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let (_dto, note) = decode_note_dto(note_json)?;
    let key = if self_note {
        *sk.ivk()
    } else {
        address_memo_key(&note.address)
    };
    encrypt_note_for_inbox(&key, denom, &note)
}

/// Trial-decrypt an encrypted PQ memo from `GET /pq/notes?since=<pos>` using the wallet's `ivk`
/// and diversified addresses `0..8`. Verifies `note.commitment() == expected_commitment` AND
/// `sk.owns_address(&note.address)` before accepting!
#[wasm_bindgen]
pub fn pq_try_decrypt_note_memo(
    seed_hex: &str,
    memo_hex: &str,
    expected_commitment_hex: &str,
    position: u64,
) -> Result<String, JsValue> {
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let expected_cm = hex_decode_32(expected_commitment_hex.trim()).map_err(err_js)?;
    let memo_bytes = hex::decode(memo_hex.trim()).map_err(err_js)?;
    let memo: PqEncryptedMemo =
        postcard::from_bytes(&memo_bytes).map_err(|e| err_js(format!("memo decode: {e:?}")))?;

    let mut candidate_keys: Vec<[u8; 32]> = Vec::with_capacity(9);
    candidate_keys.push(*sk.ivk());
    for idx in 0..8u32 {
        candidate_keys.push(address_memo_key(&sk.address(idx)));
    }

    for key in candidate_keys {
        if let Ok(plain) = memo.decrypt(&key, &expected_cm) {
            if let Ok(payload) = serde_json::from_slice::<EncryptedNotePayload>(&plain) {
                if let Ok(note_raw) = hex::decode(&payload.note_hex) {
                    if let Ok(note) = postcard::from_bytes::<PqNote>(&note_raw) {
                        if note.commitment() == expected_cm && sk.owns_address(&note.address) {
                            let dto = encode_note_dto(&payload.denom, &note, position)?;
                            return serde_json::to_string(&serde_json::json!({
                                "matched": true,
                                "note": dto,
                            }))
                            .map_err(err_js);
                        }
                    }
                }
            }
        }
    }
    serde_json::to_string(&serde_json::json!({ "matched": false })).map_err(err_js)
}

/// Multi-input shielded send & auto-consolidation (`1..=8` notes spent in ONE Ligerito HVZK proof!).
/// Also returns 512-byte padded `encrypted_memos` for both recipient & change outputs so
/// Zafu's background viewing-key scanner discovers them automatically on any device!
#[wasm_bindgen]
#[allow(clippy::too_many_arguments)]
pub fn pq_prove_multi_send(
    seed_hex: &str,
    notes_json_array: &str,
    witnesses_hex_array: &str,
    recipient_addr: &str,
    amount: u64,
    fee: u64,
    anchor_hex: &str,
    epoch: u64,
    qrom: bool,
) -> Result<String, JsValue> {
    if amount == 0 {
        return Err(err_js("send amount must be > 0"));
    }
    let seed = hex_decode_32(seed_hex.trim()).map_err(err_js)?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let sk = PqSpendKey::from_seed(seed);
    let recipient = decode_address(recipient_addr)?;

    let dtos: Vec<WasmNoteDto> = serde_json::from_str(notes_json_array).map_err(err_js)?;
    let witness_hexes: Vec<String> = serde_json::from_str(witnesses_hex_array).map_err(err_js)?;
    if dtos.is_empty() || dtos.len() > 8 || dtos.len() != witness_hexes.len() {
        return Err(err_js("multi-send requires 1..=8 notes with matching witnesses"));
    }

    let denom = dtos[0].denom.clone();
    let mut spends = Vec::with_capacity(dtos.len());
    let mut paths = Vec::with_capacity(dtos.len());
    let mut total_in: u64 = 0;
    let mut asset_id_opt = None;

    for (dto, w_hex) in dtos.iter().zip(witness_hexes.iter()) {
        let raw = hex::decode(&dto.note_hex).map_err(err_js)?;
        let note: PqNote = postcard::from_bytes(&raw).map_err(|e| err_js(format!("{e:?}")))?;
        if let Some(aid) = asset_id_opt {
            if aid != note.asset_id {
                return Err(err_js("all multi-send inputs must share the same asset_id"));
            }
        } else {
            asset_id_opt = Some(note.asset_id);
        }
        total_in = total_in
            .checked_add(note.amount)
            .ok_or_else(|| err_js("input sum overflow"))?;
        let w_bytes = hex::decode(w_hex.trim()).map_err(err_js)?;
        let path: MerklePath =
            postcard::from_bytes(&w_bytes).map_err(|e| err_js(format!("witness: {e:?}")))?;
        spends.push(SpendPlan {
            note,
            position: dto.position,
        });
        paths.push(path);
    }

    let asset_id = asset_id_opt.ok_or_else(|| err_js("no input notes"))?;
    let total_needed = amount
        .checked_add(fee)
        .ok_or_else(|| err_js("amount + fee overflow"))?;
    if total_in < total_needed {
        return Err(err_js(format!(
            "insufficient combined balance: have {total_in}, need {total_needed}"
        )));
    }
    let change_amt = total_in - total_needed;
    let out_note = PqNote::new(asset_id, amount, recipient, random_32());
    let mut outputs = vec![out_note.clone()];
    let mut encrypted_memos = vec![encrypt_note_for_inbox(
        &address_memo_key(&recipient),
        &denom,
        &out_note,
    )?];

    let change_note = if change_amt > 0 {
        let cn = PqNote::new(asset_id, change_amt, sk.address(0), random_32());
        encrypted_memos.push(encrypt_note_for_inbox(sk.ivk(), &denom, &cn)?);
        outputs.push(cn.clone());
        Some(cn)
    } else {
        None
    };

    let external_flows = if fee > 0 {
        vec![ExternalValueFlow::Fee {
            asset_id,
            amount: fee,
        }]
    } else {
        vec![]
    };

    let plan = PqTransactionPlan {
        epoch,
        spends,
        outputs,
        swaps: vec![],
        external_flows,
    };
    let (prover, profile) = prover_for(qrom);
    let t0 = now_ms();
    let (tx, metrics) = prover
        .prove_tx_with_witnesses(&plan, anchor, &paths, &sk)
        .map_err(|e| err_js(format!("multi-send prove failed: {e}")))?;
    let prove_ms = now_ms() - t0;
    let tx_bytes = postcard::to_allocvec(&tx).map_err(|e| err_js(format!("{e:?}")))?;
    let out_dto = encode_note_dto(&denom, &out_note, 0)?;
    let change_dto = match change_note {
        Some(ref cn) => Some(encode_note_dto(&denom, cn, 0)?),
        None => None,
    };

    serde_json::to_string(&serde_json::json!({
        "tx_hex": hex::encode(tx_bytes),
        "encrypted_memos": encrypted_memos,
        "prove_ms": prove_ms,
        "proof_bytes": metrics.proof_bytes,
        "profile": profile,
        "inputs_spent": dtos.len(),
        "recipient_note": out_dto,
        "change_note": change_dto,
    }))
    .map_err(err_js)
}

/// Standalone zero-trust independent verifier in browser WASM (zero witness / prover access!).
#[wasm_bindgen]
pub fn pq_verify_tx_standalone(tx_hex: &str, anchor_hex: &str) -> Result<String, JsValue> {
    let raw = hex::decode(tx_hex.trim()).map_err(err_js)?;
    let tx: PqTransaction = postcard::from_bytes(&raw).map_err(|e| err_js(format!("{e:?}")))?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let mut anchors = BTreeSet::new();
    anchors.insert(anchor);
    let t0 = now_ms();
    let res = verify_tx_independent(&tx, &anchors, |_| false);
    let verify_ms = now_ms() - t0;
    match res {
        Ok(_) => serde_json::to_string(&serde_json::json!({
            "ok": true,
            "verify_ms": verify_ms,
            "profile": format!("{:?}", tx.body.profile),
            "proof_bytes": tx.proof.byte_size(),
            "nullifiers": tx.body.nullifiers.len(),
            "outputs": tx.body.output_commitments.len(),
        }))
        .map_err(err_js),
        Err(e) => serde_json::to_string(&serde_json::json!({
            "ok": false,
            "verify_ms": verify_ms,
            "error": e.to_string(),
        }))
        .map_err(err_js),
    }
}

#[cfg(test)]
mod note_dto_tests {
    use super::*;

    #[test]
    fn note_amount_from_javascript_is_lenient() {
        // what JSON.stringify makes of u64::MAX, an odd 18-decimal amount, and a decimal string
        for (json, want) in [
            ("18446744073709552000", u64::MAX),
            ("3141592653589793000", 3141592653589793000u64),
            ("\"42\"", 42),
            ("1e3", 1000),
        ] {
            let dto: WasmNoteDto = serde_json::from_str(&format!(
                r#"{{"denom":"x","amount":{json},"position":1,"note_hex":""}}"#
            ))
            .unwrap();
            assert_eq!(dto.amount, want, "{json}");
        }
    }
}
