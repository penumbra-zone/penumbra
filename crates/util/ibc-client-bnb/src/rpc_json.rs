//! Raw RLP header from BSC JSON-RPC `eth_getBlockByNumber` output (feature `rpc-json`).
//!
//! For tests and relayer tooling only; never on the verification path. Field order: bsc
//! `core/types/block.go:98-138` (pinned commit in lib.rs). Callers must compare
//! `keccak256(rlp)` with the RPC-reported `hash`; `header_rlp_checked` does that.

use crate::keccak256;
use crate::rlp::{encode_bytes, encode_list, encode_uint_bytes};
use serde_json::Value;

fn hexb(v: &Value) -> Result<Vec<u8>, String> {
    let s = v.as_str().ok_or("field is not a string")?.trim_start_matches("0x");
    let s = if s.len() % 2 == 1 { format!("0{s}") } else { s.to_string() };
    (0..s.len()).step_by(2).map(|i| u8::from_str_radix(&s[i..i + 2], 16).map_err(|e| e.to_string())).collect()
}

/// Header RLP from the RPC JSON object.
pub fn header_rlp(h: &Value) -> Result<Vec<u8>, String> {
    let b = |k: &str| hexb(&h[k]).map(|x| encode_bytes(&x));
    let i = |k: &str| hexb(&h[k]).map(|x| encode_uint_bytes(&x));
    let mut f = vec![
        b("parentHash")?, b("sha3Uncles")?, b("miner")?, b("stateRoot")?, b("transactionsRoot")?,
        b("receiptsRoot")?, b("logsBloom")?, i("difficulty")?, i("number")?, i("gasLimit")?,
        i("gasUsed")?, i("timestamp")?, b("extraData")?, b("mixHash")?, b("nonce")?,
    ];
    for (k, is_int) in [
        ("baseFeePerGas", true), ("withdrawalsRoot", false), ("blobGasUsed", true), ("excessBlobGas", true),
        ("parentBeaconBlockRoot", false), ("requestsHash", false), ("balHash", false), ("slotNumber", true),
    ] {
        match h.get(k) {
            Some(v) if !v.is_null() => f.push(if is_int { i(k)? } else { b(k)? }),
            _ => break,
        }
    }
    Ok(encode_list(&f))
}

/// `header_rlp`, and require keccak256(rlp) == the RPC `hash`.
pub fn header_rlp_checked(h: &Value) -> Result<Vec<u8>, String> {
    let r = header_rlp(h)?;
    let want = hexb(&h["hash"])?;
    if keccak256(&r).as_slice() != want.as_slice() {
        return Err(format!("keccak(rlp) != hash for header {}", h["number"]));
    }
    Ok(r)
}

/// Block number of the RPC JSON header.
pub fn number(h: &Value) -> Result<u64, String> {
    u64::from_str_radix(h["number"].as_str().ok_or("number")?.trim_start_matches("0x"), 16).map_err(|e| e.to_string())
}
