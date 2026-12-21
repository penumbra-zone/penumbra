//! Test support: load recorded vectors from /vectors (read-only, owned by Agent 5) and
//! turn RPC JSON headers into raw RLP. Expected values (block hash, stateRoot, ...) are
//! always taken from the stored chain responses, never recomputed by the code under test.
#![allow(dead_code)]

use penumbra_ibc_client_bnb::rlp::{encode_bytes, encode_list, encode_uint_bytes};
use penumbra_ibc_client_bnb::types::{ClientState, ConsensusState, FinalizedSegment, Header};
use penumbra_ibc_client_bnb::validator_set::ValidatorSet;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::PathBuf;

pub fn vec_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests").join("vectors").join("bsc")
}

pub fn load(path: PathBuf) -> Value {
    serde_json::from_str(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}"))).unwrap()
}

pub fn hb(s: &Value) -> Vec<u8> {
    let s = s.as_str().unwrap().trim_start_matches("0x");
    let s = if s.len() % 2 == 1 { format!("0{s}") } else { s.to_string() };
    hex::decode(s).unwrap()
}

pub fn h32(s: &Value) -> [u8; 32] {
    hb(s).try_into().unwrap()
}

pub fn num(h: &Value) -> u64 {
    u64::from_str_radix(h["number"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

/// Header RLP from eth_getBlockByNumber JSON (field order: bsc core/types/block.go:98-138).
pub fn header_rlp(h: &Value) -> Vec<u8> {
    let b = |k: &str| encode_bytes(&hb(&h[k]));
    let i = |k: &str| encode_uint_bytes(&hb(&h[k]));
    let mut f = vec![
        b("parentHash"), b("sha3Uncles"), b("miner"), b("stateRoot"), b("transactionsRoot"),
        b("receiptsRoot"), b("logsBloom"), i("difficulty"), i("number"), i("gasLimit"),
        i("gasUsed"), i("timestamp"), b("extraData"), b("mixHash"), b("nonce"),
    ];
    for (k, is_int) in [
        ("baseFeePerGas", true), ("withdrawalsRoot", false), ("blobGasUsed", true), ("excessBlobGas", true),
        ("parentBeaconBlockRoot", false), ("requestsHash", false), ("balHash", false), ("slotNumber", true),
    ] {
        match h.get(k) {
            Some(v) if !v.is_null() => f.push(if is_int { i(k) } else { b(k) }),
            _ => break,
        }
    }
    encode_list(&f)
}

/// Milliseconds from the RPC (Time*1000 + MixDigest, BEP-520) as the node reports it.
pub fn rpc_ms(h: &Value) -> u64 {
    u64::from_str_radix(h["milliTimestamp"].as_str().unwrap().trim_start_matches("0x"), 16).unwrap()
}

pub struct Chain {
    pub name: &'static str,
    pub chain_id: u64,
    /// every recorded header by number
    pub by_num: BTreeMap<u64, Value>,
    /// E1, E2
    pub epochs: Vec<u64>,
    pub prev_epoch: u64,
    pub trusted_height: u64,
    pub target: u64,
    pub params: Value,
}

pub fn chain(name: &'static str) -> Chain {
    let dir = vec_dir().join(name);
    let mut by_num = BTreeMap::new();
    let mut epochs = vec![];
    let mut prev_epoch = u64::MAX;
    let mut trusted_height = 0;
    let mut chain_id = 0;
    let mut target = 0;
    let mut files: Vec<_> = std::fs::read_dir(&dir).unwrap().map(|e| e.unwrap().path()).collect();
    files.sort();
    for p in files {
        let fname = p.file_name().unwrap().to_str().unwrap().to_string();
        if fname.starts_with("epoch_") {
            let v = load(p);
            chain_id = v["chain_id"].as_u64().unwrap();
            let e = v["epoch_block"].as_u64().unwrap();
            epochs.push(e);
            let pe = &v["prev_epoch_header"];
            prev_epoch = prev_epoch.min(num(pe));
            by_num.insert(num(pe), pe.clone());
            for h in v["headers"].as_array().unwrap() {
                by_num.insert(num(h), h.clone());
            }
            if v["role"] == "E1" {
                trusted_height = v["trusted_height"].as_u64().unwrap();
            }
        } else if fname.starts_with("target_") {
            let v = load(p);
            target = v["target"].as_u64().unwrap();
            assert_eq!(v["trusted_height"].as_u64().unwrap(), trusted_height.max(v["trusted_height"].as_u64().unwrap()));
            for h in v["headers"].as_array().unwrap() {
                by_num.insert(num(h), h.clone());
            }
        }
    }
    epochs.sort();
    let params = load(dir.join("params.json"));
    Chain { name, chain_id, by_num, epochs, prev_epoch, trusted_height, target, params }
}

impl Chain {
    pub fn rlp(&self, n: u64) -> Vec<u8> {
        header_rlp(self.by_num.get(&n).unwrap_or_else(|| panic!("{} header {n} not recorded", self.name)))
    }
    pub fn json(&self, n: u64) -> &Value {
        &self.by_num[&n]
    }
    /// headers [from, to] as raw RLP
    pub fn range(&self, from: u64, to: u64) -> Vec<Vec<u8>> {
        (from..=to).map(|n| self.rlp(n)).collect()
    }
    /// A finality segment headed at `head` with `len` headers (head + descendants).
    pub fn segment(&self, head: u64, len: u64) -> FinalizedSegment {
        FinalizedSegment { headers: self.range(head, head + len - 1) }
    }
    /// Validator set announced by epoch header `e` (raw section bytes).
    pub fn set_bytes(&self, e: u64) -> Vec<u8> {
        let h = penumbra_ibc_client_bnb::header::BscHeader::decode(&self.rlp(e)).unwrap();
        h.validator_section(1000).unwrap().unwrap().to_vec()
    }
    pub fn set(&self, e: u64) -> ValidatorSet {
        ValidatorSet::decode(&self.set_bytes(e)).unwrap()
    }
    pub fn client_state(&self) -> ClientState {
        ClientState {
            chain_id: self.chain_id,
            ibc_handler_address: vec![0x11; 20],
            latest_height: self.trusted_height,
            trusting_period_secs: penumbra_ibc_client_bnb::verify::proposed_trusting_period_secs(self.chain_id),
            max_clock_drift_secs: 15,
            frozen: false,
            fork_rules_version: penumbra_ibc_client_bnb::fork::FORK_RULES_VERSION,
        }
    }
    /// Bootstrap trust root (what create-client would carry): trusted header E1-5, validator
    /// set announced at E1-1000, already in force at E1-5 (995 blocks after E1-1000, past any
    /// switch offset (n/2+1)*tl-1 <= 87 seen on either chain).
    pub fn trusted_consensus_state(&self) -> ConsensusState {
        let h = self.json(self.trusted_height);
        let s = self.set(self.prev_epoch);
        ConsensusState {
            state_root: hb(&h["stateRoot"]),
            timestamp_ms: rpc_ms(h),
            announced_validator_set_hash: s.hash().to_vec(),
            active_validator_set_hash: s.hash().to_vec(),
        }
    }
    pub fn now_after(&self, ms: u64) -> u64 {
        ms + 5_000
    }
    /// Header message trusted at `trusted` (with its consensus-state sets) and the given segments.
    pub fn header_msg(&self, trusted: u64, cur: &[u8], prev: &[u8], segments: Vec<FinalizedSegment>) -> Header {
        Header {
            trusted_height: trusted,
            trusted_announced_validators: cur.to_vec(),
            trusted_active_validators: if cur == prev { vec![] } else { prev.to_vec() },
            segments,
        }
    }
    /// Number of headers needed after `head` (incl. head) for direct finality: up to the first
    /// header carrying an attestation with source = head, target = head+1.
    pub fn finality_len(&self, head: u64) -> u64 {
        for n in head + 1..head + 12 {
            let h = penumbra_ibc_client_bnb::header::BscHeader::decode(&self.rlp(n)).unwrap();
            if let Some(a) = h.attestation(1000).unwrap() {
                if a.data.source_number == head && a.data.target_number == head + 1 {
                    return n - head + 1;
                }
            }
        }
        panic!("no finalizing attestation for {head} recorded");
    }
}
