//! Browser WASM prover & zero-trust verifier for `penumbra-2` (`zafu-beta` & `penumbra-web`).

use std::collections::HashSet;

use penumbra_pq_pool::{
    asset_id_from_denom, hex_decode_32, verify_tx_independent, ExternalValueFlow, MerklePath,
    PqAddress, PqNote, PqSpendKey, PqSwapBody, PqTransaction, PqTransactionPlan, PqTxProver,
    SecurityProfile,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use wasm_bindgen::prelude::*;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct WasmNoteDto {
    pub denom: String,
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
    let mut b = [0u8; 32];
    b[..16].copy_from_slice(&a.diversifier);
    b[16..32].copy_from_slice(&a.spend_tag);
    format!("penumbra2_{}", hex::encode(b))
}

fn decode_address(s: &str) -> Result<PqAddress, JsValue> {
    let raw = s.trim().strip_prefix("penumbra2_").unwrap_or(s.trim());
    let b = hex_decode_32(raw).map_err(err_js)?;
    let mut diversifier = [0u8; 16];
    let mut spend_tag = [0u8; 16];
    diversifier.copy_from_slice(&b[..16]);
    spend_tag.copy_from_slice(&b[16..32]);
    Ok(PqAddress {
        diversifier,
        spend_tag,
    })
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

fn decode_note_dto(note_json: &str) -> Result<(WasmNoteDto, PqNote), JsValue> {
    let dto: WasmNoteDto = serde_json::from_str(note_json).map_err(err_js)?;
    let raw = hex::decode(&dto.note_hex).map_err(err_js)?;
    let note: PqNote = postcard::from_bytes(&raw).map_err(|e| err_js(format!("{e:?}")))?;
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
    let addr = encode_address(&sk.address(0));
    serde_json::to_string(&serde_json::json!({
        "seed_hex": hex::encode(seed),
        "address": addr,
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
    let addr = encode_address(&sk.address(0));
    serde_json::to_string(&serde_json::json!({
        "seed_hex": hex::encode(seed),
        "address": addr,
    }))
    .map_err(err_js)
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
    if amount == 0 {
        return Err(err_js("migration amount must be > 0"));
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
        external_flows: vec![ExternalValueFlow::PoolMigrateIn {
            asset_id,
            amount,
            penumbra1_nullifier: random_32(),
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

/// Standalone zero-trust independent verifier in browser WASM (zero witness / prover access!).
#[wasm_bindgen]
pub fn pq_verify_tx_standalone(tx_hex: &str, anchor_hex: &str) -> Result<String, JsValue> {
    let raw = hex::decode(tx_hex.trim()).map_err(err_js)?;
    let tx: PqTransaction = postcard::from_bytes(&raw).map_err(|e| err_js(format!("{e:?}")))?;
    let anchor = hex_decode_32(anchor_hex.trim()).map_err(err_js)?;
    let mut anchors = HashSet::new();
    anchors.insert(anchor);
    let t0 = now_ms();
    let res = verify_tx_independent(&tx, &anchors, |_| false);
    let verify_ms = now_ms() - t0;
    match res {
        Ok(_) => serde_json::to_string(&serde_json::json!({
            "ok": true,
            "verify_ms": verify_ms,
            "profile": format!("{:?}", tx.body.profile),
            "proof_bytes": tx.ligerito_hvzk_proof.len(),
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
