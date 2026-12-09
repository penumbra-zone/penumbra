//! Persistent `penumbra-2` PQ wallet with automatic note tracking & coin selection.

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::keys::{asset_id_from_denom, AssetId, PqAddress, PqNote, PqSpendKey};
use crate::tx::SpendPlan;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct TrackedNote {
    pub denom: String,
    pub note: PqNote,
    pub position: u64,
    pub spent: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PqWalletFile {
    pub seed_hex: String,
    pub next_diversifier: u32,
    pub notes: Vec<TrackedNote>,
}

impl PqWalletFile {
    pub fn generate_new(seed: [u8; 32]) -> Self {
        let mut hex_str = String::with_capacity(64);
        for b in seed {
            use std::fmt::Write;
            let _ = write!(&mut hex_str, "{b:02x}");
        }
        Self {
            seed_hex: hex_str,
            next_diversifier: 0,
            notes: Vec::new(),
        }
    }

    pub fn load(path: &Path) -> Result<Self, String> {
        let txt = std::fs::read_to_string(path).map_err(|e| format!("read wallet: {e}"))?;
        serde_json::from_str(&txt).map_err(|e| format!("parse wallet: {e}"))
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("mkdir wallet dir: {e}"))?;
        }
        let txt = serde_json::to_string_pretty(self).map_err(|e| format!("encode wallet: {e}"))?;
        let tmp_path = path.with_extension("tmp");
        {
            use std::io::Write as _;
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create(true).truncate(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt as _;
                opts.mode(0o600);
            }
            let mut f = opts.open(&tmp_path).map_err(|e| format!("create wallet tmp: {e}"))?;
            f.write_all(txt.as_bytes()).map_err(|e| format!("write wallet tmp: {e}"))?;
            let _ = f.sync_all();
        }
        std::fs::rename(&tmp_path, path).map_err(|e| format!("commit wallet file: {e}"))
    }

    pub fn spend_key(&self) -> Result<PqSpendKey, String> {
        let bytes = hex_decode_32(&self.seed_hex)?;
        Ok(PqSpendKey::from_seed(bytes))
    }

    pub fn default_address(&self) -> Result<PqAddress, String> {
        Ok(self.spend_key()?.address(0))
    }

    pub fn next_address(&mut self) -> Result<PqAddress, String> {
        let idx = self.next_diversifier;
        self.next_diversifier = self
            .next_diversifier
            .checked_add(1)
            .ok_or_else(|| "diversifier index overflow".to_string())?;
        Ok(self.spend_key()?.address(idx))
    }

    pub fn record_note(&mut self, denom: &str, note: PqNote, position: u64) {
        self.notes.push(TrackedNote {
            denom: denom.to_string(),
            note,
            position,
            spent: false,
        });
    }

    pub fn balances(&self) -> BTreeMap<String, u64> {
        let mut out: BTreeMap<String, u64> = BTreeMap::new();
        for tn in &self.notes {
            if !tn.spent {
                let entry = out.entry(tn.denom.clone()).or_default();
                *entry = entry.saturating_add(tn.note.amount);
            }
        }
        out
    }

    /// Select unspent notes for `denom` totaling at least `needed`, returning `(SpendPlans, selected_indices, total)`.
    pub fn select_notes(
        &self,
        denom: &str,
        needed: u64,
    ) -> Result<(Vec<SpendPlan>, Vec<usize>, u64), String> {
        let target_asset: AssetId = asset_id_from_denom(denom);
        let mut plans = Vec::new();
        let mut indices = Vec::new();
        let mut total = 0u64;
        for (i, tn) in self.notes.iter().enumerate() {
            if !tn.spent && tn.note.asset_id == target_asset {
                plans.push(SpendPlan {
                    note: tn.note.clone(),
                    position: tn.position,
                });
                indices.push(i);
                total = total.saturating_add(tn.note.amount);
                if total >= needed {
                    break;
                }
            }
        }
        if total < needed {
            return Err(format!(
                "insufficient {denom} balance: have {total}, need {needed}"
            ));
        }
        Ok((plans, indices, total))
    }

    pub fn mark_spent(&mut self, indices: &[usize]) {
        for &i in indices {
            if let Some(tn) = self.notes.get_mut(i) {
                tn.spent = true;
            }
        }
    }
}

pub fn hex_decode_32(s: &str) -> Result<[u8; 32], String> {
    if s.len() != 64 || !s.is_ascii() {
        return Err(format!("expected 64 ASCII hex chars, got {} bytes", s.len()));
    }
    let mut out = [0u8; 32];
    for i in 0..32 {
        out[i] = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16)
            .map_err(|_| format!("invalid hex at byte {i}"))?;
    }
    Ok(out)
}
