//! `pcli pq`: native `penumbra-2` post-quantum wallet & DEX subcommands inside the real `pcli` binary.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use penumbra_pq_pool::{
    asset_id_from_denom, auction_nft_asset_id, blake3_hash, delegation_asset_id, hex_decode_32,
    unbonding_asset_id, ExternalValueFlow, GovVoteWitness, Hash32, MerklePath, PqAddress, PqNote,
    PqSwapBody, PqTransaction, PqTransactionPlan, PqTxProver, PqWalletFile, SecurityProfile,
};
use rand::RngCore;
use serde::{Deserialize, Serialize};

use crate::opt::OutputFormat;

mod compute;

#[derive(Debug, clap::Args)]
pub struct PqCmd {
    /// Override `penumbra-2` PQ wallet file path (defaults to `<pcli-home>/pq-wallet.json`).
    #[clap(long)]
    pub wallet: Option<PathBuf>,
    /// `pd pq-devnet` RPC endpoint URL.
    #[clap(long, default_value = "http://127.0.0.1:26657")]
    pub rpc: String,
    /// Use QROM-hardened q=220 Ligerito HVZK proofs (instead of classical q=148).
    #[clap(long)]
    pub qrom: bool,
    #[clap(subcommand)]
    pub subcmd: PqSubcmd,
}

#[derive(Debug, clap::Subcommand)]
pub enum PqSubcmd {
    /// Compute credits: tokenized AI tokens (providers, SKUs, mint/refund, PayWord channels).
    #[clap(subcommand)]
    Compute(compute::ComputeCmd),
    /// Generate a fresh `penumbra-2` PQ wallet (32 B seed -> WOTS+C spend seed + nk).
    Init {
        #[clap(long)]
        seed_hex: Option<String>,
    },
    /// Show your default `penumbra-2` shielded address.
    Address,
    /// Show local `penumbra-2` shielded balances.
    Balance,
    /// Pick up notes minted on `penumbra-2` for this wallet's `penumbra-1` migration burns.
    Sync,
    /// Query live Simplex BFT + ZODA + Tachyon status from `pd pq-devnet`.
    Status,
    /// Migrate value from frozen `penumbra-1` into `penumbra-2` via the audited turnstile.
    Migrate {
        #[clap(long, default_value = "upenumbra")]
        asset: String,
        #[clap(long)]
        amount: u64,
    },
    /// Credit a finalized `opZEC` (Orchard) or `pBTC` (Taproot) FROST bridge deposit into `penumbra-2`.
    FrostMint {
        #[clap(long, default_value = "zcash-orchard")]
        chain: String,
        #[clap(long, default_value = "opZEC")]
        asset: String,
        #[clap(long)]
        amount: u64,
    },
    /// Send a shielded `penumbra-2` transaction (ONE Ligerito HVZK proof + per-note 272 B WOTS+C).
    Send {
        #[clap(long)]
        to: String,
        #[clap(long, default_value = "upenumbra")]
        asset: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value_t = 10)]
        fee: u64,
    },
    /// Submit a shielded `penumbra-2` DEX swap.
    Swap {
        #[clap(long, default_value = "upenumbra")]
        from: String,
        #[clap(long, default_value = "opZEC")]
        to_asset: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value_t = 10)]
        fee: u64,
    },
    /// Open a multi-level DEX market-making LP quote ladder in ONE ~20ms Ligerito HVZK proof!
    LpLadder {
        #[clap(long, default_value = "upenumbra")]
        base: String,
        #[clap(long, default_value = "USDC")]
        quote: String,
        /// Total base asset amount split evenly across all `levels` LP positions.
        #[clap(long)]
        amount: u64,
        /// Number of price levels to open in ONE Ligerito proof (e.g. 10 or 30).
        #[clap(long, default_value_t = 10)]
        levels: u32,
        /// Starting price numerator `p` per `10_000` `q` (e.g. 5200 = 0.52 quote/base).
        #[clap(long, default_value_t = 5200)]
        start_price_bps: u64,
        /// Step between levels in bps (e.g. 100 = +0.01 quote/base per rung).
        #[clap(long, default_value_t = 100)]
        step_bps: u64,
        /// LP swap fee in bps (default 30 = 0.30%).
        #[clap(long, default_value_t = 30)]
        fee_bps: u32,
        #[clap(long, default_value_t = 10)]
        fee: u64,
    },
    /// Burn `opZEC` or `pBTC` in `penumbra-2` to queue a validator 67-of-100 FROST withdrawal.
    Withdraw {
        #[clap(long, default_value = "zcash-orchard")]
        chain: String,
        #[clap(long, default_value = "opZEC")]
        asset: String,
        #[clap(long)]
        amount: u64,
        #[clap(long)]
        dest_hex: String,
        #[clap(long, default_value_t = 0)]
        fee: u64,
    },
    /// Delegate liquid UM to a validator inside `penumbra-2` (mints shielded `udelegation_<val>`).
    Delegate {
        #[clap(long, default_value = "rotko-val-0")]
        validator: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value_t = 10)]
        fee: u64,
    },
    /// Cast a private zero-knowledge governance vote (`yes` / `no` / `abstain`) WITHOUT spending your stake!
    Vote {
        #[clap(long)]
        proposal_id: u64,
        #[clap(long, default_value = "yes")]
        choice: String,
        #[clap(long, default_value = "rotko-val-0")]
        validator: String,
    },
    /// Begin unbonding staked `udelegation_<val>` notes into `unbonding_<val>_<epoch>`.
    Undelegate {
        #[clap(long, default_value = "rotko-val-0")]
        validator: String,
        #[clap(long)]
        amount: u64,
    },
    /// Schedule a private Dutch auction locking input tokens behind a shielded Auction NFT.
    Auction {
        #[clap(long, default_value = "upenumbra")]
        from: String,
        #[clap(long, default_value = "USDC")]
        to: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value_t = 1)]
        min_output: u64,
        #[clap(long, default_value_t = 1_000_000)]
        max_output: u64,
        #[clap(long, default_value_t = 100)]
        duration_blocks: u64,
        #[clap(long, default_value_t = 10)]
        fee: u64,
    },
    /// Credit an inbound ICS-20 IBC v1 packet directly into `penumbra-2` PQ notes (zero v1 Groth16).
    IbcRecv {
        #[clap(long, default_value = "channel-2")]
        channel: String,
        #[clap(long)]
        seq: u64,
        #[clap(long, default_value = "USDC")]
        asset: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value = "noble1sender")]
        sender: String,
    },
    /// Withdraw a `penumbra-2` PQ note directly over an IBC v1 channel (`channel-0`, `channel-2`, ...).
    IbcWithdraw {
        #[clap(long, default_value = "channel-2")]
        channel: String,
        #[clap(long)]
        to: String,
        #[clap(long, default_value = "USDC")]
        asset: String,
        #[clap(long)]
        amount: u64,
        #[clap(long, default_value_t = 0)]
        fee: u64,
    },
}

#[derive(Deserialize)]
struct StatusDto {
    height: u64,
    epoch: u64,
    anchor_root: String,
    #[serde(flatten)]
    rest: serde_json::Value,
}

#[derive(Deserialize)]
struct WitnessDto {
    anchor_root: String,
    epoch: u64,
    path_hex: String,
}

#[derive(Serialize)]
struct SubmitTxReq {
    tx_hex: String,
}

#[derive(Deserialize, Serialize)]
struct SubmitTxResp {
    ok: bool,
    height: u64,
    view: u64,
    epoch: u64,
    first_output_pos: u64,
    output_count: usize,
    block_ms: f64,
    zoda_root: String,
    notarize_bytes: usize,
    finalize_bytes: usize,
    error: Option<String>,
}

fn encode_address(a: &PqAddress) -> String {
    a.to_penumbra2_string()
}

fn decode_address(s: &str) -> Result<PqAddress> {
    if let Some(a) = PqAddress::from_penumbra2_string(s) {
        return Ok(a);
    }
    let raw = s.strip_prefix("penumbra2_").unwrap_or(s);
    let b = hex::decode(raw).map_err(|e| anyhow!("{e}"))?;
    PqAddress::from_bytes(&b).ok_or_else(|| anyhow!("invalid penumbra2 address"))
}

fn random_32() -> [u8; 32] {
    let mut out = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut out);
    out
}

#[derive(Deserialize)]
struct MigrateInfoDto {
    #[serde(default)]
    minted: Vec<MigrationMintDto>,
}

#[derive(Deserialize)]
struct MigrationMintDto {
    seq: u64,
    denom: String,
    amount: String,
    receiver: String,
    position: u64,
}

async fn get_status(client: &reqwest::Client, rpc: &str) -> Result<StatusDto> {
    client
        .get(format!("{rpc}/status"))
        .send()
        .await
        .context("GET /status")?
        .error_for_status()?
        .json()
        .await
        .context("parse /status")
}

async fn get_witness(
    client: &reqwest::Client,
    rpc: &str,
    pos: u64,
) -> Result<(Hash32, u64, MerklePath)> {
    let w: WitnessDto = client
        .get(format!("{rpc}/witness/{pos}"))
        .send()
        .await
        .context("GET /witness")?
        .error_for_status()?
        .json()
        .await
        .context("parse /witness")?;
    let anchor = hex_decode_32(&w.anchor_root).map_err(|e| anyhow!("{e}"))?;
    let bytes = hex::decode(&w.path_hex).context("decode witness hex")?;
    let path: MerklePath = postcard::from_bytes(&bytes).map_err(|e| anyhow!("{e:?}"))?;
    Ok((anchor, w.epoch, path))
}

async fn submit_tx(
    client: &reqwest::Client,
    rpc: &str,
    tx: &PqTransaction,
) -> Result<SubmitTxResp> {
    let tx_bytes = postcard::to_allocvec(tx).map_err(|e| anyhow!("{e:?}"))?;
    let resp: SubmitTxResp = client
        .post(format!("{rpc}/submit_tx"))
        .json(&SubmitTxReq {
            tx_hex: hex::encode(tx_bytes),
        })
        .send()
        .await
        .context("POST /submit_tx")?
        .json()
        .await
        .context("parse /submit_tx")?;
    if !resp.ok {
        bail!("transaction rejected by Simplex consensus: {:?}", resp.error);
    }
    Ok(resp)
}

impl PqCmd {
    pub async fn exec(&self, home: &Path, output: Option<OutputFormat>) -> Result<()> {
        let wallet_path = self
            .wallet
            .clone()
            .unwrap_or_else(|| home.join("pq-wallet.json"));
        let profile = if self.qrom {
            SecurityProfile::Qrom128
        } else {
            SecurityProfile::Classical100
        };
        let as_json = matches!(output, Some(OutputFormat::Json));
        let client = reqwest::Client::new();

        match &self.subcmd {
            PqSubcmd::Compute(cmd) => {
                compute::exec(cmd, &client, &self.rpc, &wallet_path, profile).await?;
            }
            PqSubcmd::Init { seed_hex } => {
                let seed = match seed_hex {
                    Some(h) => hex_decode_32(h).map_err(|e| anyhow!("{e}"))?,
                    None => random_32(),
                };
                let wf = PqWalletFile::generate_new(seed);
                let addr = encode_address(&wf.default_address().map_err(|e| anyhow!("{e}"))?);
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                if as_json {
                    println!(
                        "{}",
                        serde_json::json!({ "wallet": wallet_path, "address": addr })
                    );
                } else {
                    println!("initialized penumbra-2 PQ wallet at {}", wallet_path.display());
                    println!("address: {addr}");
                }
            }
            PqSubcmd::Address => {
                let wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let addr = encode_address(&wf.default_address().map_err(|e| anyhow!("{e}"))?);
                if as_json {
                    println!("{}", serde_json::json!({ "address": addr }));
                } else {
                    println!("{addr}");
                }
            }
            PqSubcmd::Balance => {
                let wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!("{}", serde_json::to_string_pretty(&wf.balances())?);
            }
            PqSubcmd::Sync => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let info: MigrateInfoDto = client
                    .get(format!("{}/migrate/info", self.rpc))
                    .send()
                    .await
                    .context("GET /migrate/info")?
                    .error_for_status()?
                    .json()
                    .await
                    .context("parse /migrate/info")?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                // every address handed out so far (`pq migrate` takes a fresh one each time)
                let ours: Vec<PqAddress> = (0..wf.next_diversifier.max(1)).map(|d| sk.address(d)).collect();
                let mut found = Vec::new();
                for m in &info.minted {
                    let Some(addr) = ours.iter().find(|a| encode_address(a) == m.receiver) else {
                        continue;
                    };
                    if wf.notes.iter().any(|tn| tn.position == m.position) {
                        continue;
                    }
                    let amount: u64 = m.amount.parse().with_context(|| format!("amount {}", m.amount))?;
                    let note = penumbra_pq_pool::pool::migration_note(m.seq, &m.denom, amount, addr.clone());
                    // the node's tree must hold exactly this note at that position, or it is unspendable
                    let (anchor, _, path) = get_witness(&client, &self.rpc, m.position).await?;
                    if !path.verify(&note.commitment(), &anchor) {
                        bail!("migration seq {} at position {}: the node's tree does not hold the expected note", m.seq, m.position);
                    }
                    wf.record_note(&m.denom, note, m.position);
                    found.push(serde_json::json!({ "seq": m.seq, "denom": m.denom, "amount": m.amount, "position": m.position }));
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                if as_json {
                    println!("{}", serde_json::json!({ "synced": found, "balances": wf.balances() }));
                } else {
                    println!("[pcli pq sync] {} new migrated note(s)", found.len());
                    println!("{}", serde_json::to_string_pretty(&wf.balances())?);
                }
            }
            PqSubcmd::Status => {
                let st = get_status(&client, &self.rpc).await?;
                let mut val = st.rest;
                if let Some(obj) = val.as_object_mut() {
                    obj.insert("height".into(), st.height.into());
                    obj.insert("epoch".into(), st.epoch.into());
                    obj.insert("anchor_root".into(), st.anchor_root.into());
                }
                println!("{}", serde_json::to_string_pretty(&val)?);
            }
            PqSubcmd::Migrate { asset, amount } => {
                // Migration burns value on penumbra-1 with an Ics20Withdrawal on the reserved
                // penumbra-2 channel; penumbra-1 verifies the spends and the chain mints the v2
                // note by consensus. A public PoolMigrateIn is refused by every node.
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let addr = wf.next_address().map_err(|e| anyhow!("{e}"))?;
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let cmd = format!(
                    "pcli tx withdraw --channel {} --to {} {amount}{asset}",
                    u64::MAX,
                    addr.to_penumbra2_string()
                );
                if as_json {
                    println!("{}", serde_json::json!({ "action": "migrate", "run": cmd }));
                } else {
                    println!("[pcli pq migrate] burn on penumbra-1 and mint on penumbra-2 by running:\n  {cmd}");
                    println!("then, once penumbra-2 has minted it: pcli pq sync");
                }
            }
            PqSubcmd::FrostMint {
                chain,
                asset,
                amount,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let st = get_status(&client, &self.rpc).await?;
                let anchor = hex_decode_32(&st.anchor_root).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let addr = wf.next_address().map_err(|e| anyhow!("{e}"))?;
                let note = PqNote::new(asset_id_from_denom(asset), *amount, addr, random_32());
                let plan = PqTransactionPlan {
                    epoch: st.epoch,
                    spends: vec![],
                    outputs: vec![note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::FrostBridgeMint {
                        chain_tag: chain.clone(),
                        asset_id: asset_id_from_denom(asset),
                        amount: *amount,
                        source_txid: random_32(),
                    }],
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &[], &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.record_note(asset, note, res.first_output_pos);
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq frost-mint] OK chain={chain} height={} +{amount} {asset} pos={} prove={:.1}ms block={:.1}ms",
                    res.height, res.first_output_pos, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::Send {
                to,
                asset,
                amount,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let dest = decode_address(to)?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(asset, needed).map_err(|e| anyhow!("{e}"))?;

                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }

                let aid = asset_id_from_denom(asset);
                let out_note = PqNote::new(aid, *amount, dest, random_32());
                let is_self_send = wf
                    .default_address()
                    .map(|mine| mine.spend_tag == dest.spend_tag)
                    .unwrap_or(false);
                let mut outputs = vec![out_note.clone()];
                let change = total_in - needed;
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        aid,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows: if *fee > 0 {
                        vec![ExternalValueFlow::Fee {
                            asset_id: aid,
                            amount: *fee,
                        }]
                    } else {
                        vec![]
                    },
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                if is_self_send {
                    wf.record_note(asset, out_note, res.first_output_pos);
                }
                if let Some(cn) = change_note {
                    wf.record_note(asset, cn, res.first_output_pos + 1);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq send] OK height={} epoch={} sent={amount} {asset} fee={fee} change={change} prove={:.1}ms wots={:.3}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, pm.prove_ms, pm.wots_ms, res.block_ms
                );
            }
            PqSubcmd::Swap {
                from,
                to_asset,
                amount,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(from, needed).map_err(|e| anyhow!("{e}"))?;

                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let a1 = asset_id_from_denom(from);
                let a2 = asset_id_from_denom(to_asset);
                let change = total_in - needed;
                let mut outputs = Vec::new();
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        a1,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![PqSwapBody {
                        asset_1: a1,
                        asset_2: a2,
                        delta_1_i: *amount,
                        delta_2_i: 0,
                        swap_commitment: random_32(),
                    }],
                    external_flows: if *fee > 0 {
                        vec![ExternalValueFlow::Fee {
                            asset_id: a1,
                            amount: *fee,
                        }]
                    } else {
                        vec![]
                    },
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                if let Some(cn) = change_note {
                    wf.record_note(from, cn, res.first_output_pos);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq swap] OK height={} epoch={} swapped={amount} {from} -> {to_asset} prove={:.1}ms block={:.1}ms",
                    res.height, res.epoch, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::LpLadder {
                base,
                quote,
                amount,
                levels,
                start_price_bps,
                step_bps,
                fee_bps,
                fee,
            } => {
                if *levels == 0 || *levels > 64 {
                    bail!("levels must be 1..=64");
                }
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(base, needed).map_err(|e| anyhow!("{e}"))?;

                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }

                let a1 = asset_id_from_denom(base);
                let a2 = asset_id_from_denom(quote);
                let per_level = amount / (*levels as u64);
                let remainder = amount % (*levels as u64);
                if per_level == 0 {
                    bail!("amount must be >= levels");
                }

                let mut external_flows = Vec::with_capacity(*levels as usize + 1);
                for lvl in 0..*levels {
                    let r1 = if lvl == 0 { per_level + remainder } else { per_level };
                    let p = start_price_bps.saturating_add((lvl as u64).saturating_mul(*step_bps));
                    external_flows.push(ExternalValueFlow::DexPositionOpen {
                        asset_1: a1,
                        asset_2: a2,
                        r1,
                        r2: 0,
                        p,
                        q: 10_000,
                        fee_bps: *fee_bps,
                        nonce: random_32(),
                    });
                }
                if *fee > 0 {
                    external_flows.push(ExternalValueFlow::Fee {
                        asset_id: a1,
                        amount: *fee,
                    });
                }

                let change = total_in - needed;
                let mut outputs = Vec::new();
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        a1,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };

                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows,
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                if let Some(cn) = change_note {
                    wf.record_note(base, cn, res.first_output_pos);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq lp-ladder] OK height={} epoch={} opened={} DEX LP positions ({amount} {base} vs {quote}) in 1 proof! prove={:.1}ms proof={:.1}KB block={:.1}ms ({profile:?})",
                    res.height, res.epoch, levels, pm.prove_ms, pm.proof_bytes as f64 / 1024.0, res.block_ms
                );
            }
            PqSubcmd::Withdraw {
                chain,
                asset,
                amount,
                dest_hex,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let dest_hash = hex_decode_32(dest_hex).map_err(|e| anyhow!("{e}"))?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(asset, needed).map_err(|e| anyhow!("{e}"))?;

                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let aid = asset_id_from_denom(asset);
                let change = total_in - needed;
                let mut outputs = Vec::new();
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        aid,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let mut external_flows = vec![ExternalValueFlow::FrostBridgeBurn {
                    chain_tag: chain.clone(),
                    asset_id: aid,
                    amount: *amount,
                    destination_addr_hash: dest_hash,
                }];
                if *fee > 0 {
                    external_flows.push(ExternalValueFlow::Fee {
                        asset_id: aid,
                        amount: *fee,
                    });
                }
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows,
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                if let Some(cn) = change_note {
                    wf.record_note(asset, cn, res.first_output_pos);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq withdraw] OK height={} burned={amount} {asset} for {chain} FROST custody signing! prove={:.1}ms block={:.1}ms",
                    res.height, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::Delegate {
                validator,
                amount,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes("upenumbra", needed).map_err(|e| anyhow!("{e}"))?;
                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let um_id = asset_id_from_denom("upenumbra");
                let val_id = blake3_hash(b"penumbra2-validator-id", validator.as_bytes());
                let del_id = delegation_asset_id(&val_id);
                let del_note = PqNote::new(
                    del_id,
                    *amount,
                    wf.next_address().map_err(|e| anyhow!("{e}"))?,
                    random_32(),
                );
                let mut outputs = vec![del_note.clone()];
                let change = total_in - needed;
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        um_id,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let mut flows = vec![ExternalValueFlow::StakeDelegate {
                    validator_id: val_id,
                    um_asset_id: um_id,
                    delegation_asset_id: del_id,
                    unbonded_amount: *amount,
                    delegation_amount: *amount,
                }];
                if *fee > 0 {
                    flows.push(ExternalValueFlow::Fee {
                        asset_id: um_id,
                        amount: *fee,
                    });
                }
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows: flows,
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                let del_denom = format!("udelegation_{validator}");
                wf.record_note(&del_denom, del_note, res.first_output_pos);
                if let Some(cn) = change_note {
                    wf.record_note("upenumbra", cn, res.first_output_pos + 1);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq delegate] OK height={} epoch={} staked={} UM -> {del_denom} pos={} prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, amount, res.first_output_pos, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::Vote {
                proposal_id,
                choice,
                validator,
            } => {
                let vote_choice: u8 = match choice.to_lowercase().as_str() {
                    "abstain" | "0" => 0,
                    "yes" | "1" => 1,
                    "no" | "2" => 2,
                    _ => bail!("invalid vote choice '{choice}' (use yes, no, or abstain)"),
                };
                let wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let del_denom = format!("udelegation_{validator}");
                let (spends, _idxs, _tot) =
                    wf.select_notes(&del_denom, 1).map_err(|e| anyhow!("{e}"))?;
                let sp = spends
                    .into_iter()
                    .next()
                    .ok_or_else(|| anyhow!("no staked {del_denom} note found"))?;
                let (anchor, epoch, path) = get_witness(&client, &self.rpc, sp.position).await?;
                let val_id = blake3_hash(b"penumbra2-validator-id", validator.as_bytes());
                let voting_power = sp.note.amount;
                let vote_nf = sk.derive_gov_vote_nullifier(*proposal_id, &sp.note.commitment());
                let gv = GovVoteWitness {
                    proposal_id: *proposal_id,
                    vote_choice,
                    validator_id: val_id,
                    delegation_note: sp.note,
                    path,
                };
                let plan = PqTransactionPlan {
                    epoch,
                    spends: vec![],
                    outputs: vec![],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::GovernanceDelegatorVote {
                        proposal_id: *proposal_id,
                        vote_choice,
                        validator_id: val_id,
                        voting_power,
                        vote_nullifier: vote_nf,
                    }],
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_votes(&plan, anchor, &[], &[gv], &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                println!(
                    "[pcli pq vote] OK height={} epoch={} proposal=#{} choice={} power={} (stake NOT spent!) prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, proposal_id, choice, voting_power, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::Undelegate { validator, amount } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let del_denom = format!("udelegation_{validator}");
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(&del_denom, *amount).map_err(|e| anyhow!("{e}"))?;
                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let val_id = blake3_hash(b"penumbra2-validator-id", validator.as_bytes());
                let del_id = delegation_asset_id(&val_id);
                let unb_id = unbonding_asset_id(&val_id, epoch);
                let unb_note = PqNote::new(
                    unb_id,
                    *amount,
                    wf.next_address().map_err(|e| anyhow!("{e}"))?,
                    random_32(),
                );
                let mut outputs = vec![unb_note.clone()];
                let change = total_in - *amount;
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        del_id,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::StakeUndelegate {
                        validator_id: val_id,
                        delegation_asset_id: del_id,
                        unbonding_asset_id: unb_id,
                        delegation_amount: *amount,
                        unbonding_amount: *amount,
                        start_epoch: epoch,
                    }],
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                let unb_denom = format!("unbonding_{validator}_{epoch}");
                wf.record_note(&unb_denom, unb_note, res.first_output_pos);
                if let Some(cn) = change_note {
                    wf.record_note(&del_denom, cn, res.first_output_pos + 1);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq undelegate] OK height={} epoch={} unbonding={} -> {unb_denom} prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, amount, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::Auction {
                from,
                to,
                amount,
                min_output,
                max_output,
                duration_blocks,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let st = get_status(&client, &self.rpc).await?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(from, needed).map_err(|e| anyhow!("{e}"))?;
                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let in_id = asset_id_from_denom(from);
                let out_id = asset_id_from_denom(to);
                let auction_id = random_32();
                let auc_nft_id = auction_nft_asset_id(&auction_id);
                let auc_note = PqNote::new(
                    auc_nft_id,
                    1,
                    wf.next_address().map_err(|e| anyhow!("{e}"))?,
                    random_32(),
                );
                let mut outputs = vec![auc_note.clone()];
                let change = total_in - needed;
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        in_id,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let mut flows = vec![ExternalValueFlow::DutchAuctionSchedule {
                    auction_id,
                    input_asset: in_id,
                    output_asset: out_id,
                    input_amount: *amount,
                    min_output: *min_output,
                    max_output: *max_output,
                    start_height: st.height + 1,
                    end_height: st.height + 1 + (*duration_blocks).max(1),
                    auction_nft_id: auc_nft_id,
                }];
                if *fee > 0 {
                    flows.push(ExternalValueFlow::Fee {
                        asset_id: in_id,
                        amount: *fee,
                    });
                }
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows: flows,
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                let auc_denom = format!("auctionnft_{}", hex::encode(&auction_id[..8]));
                wf.record_note(&auc_denom, auc_note, res.first_output_pos);
                if let Some(cn) = change_note {
                    wf.record_note(from, cn, res.first_output_pos + 1);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq auction] OK height={} epoch={} scheduled={amount} {from} -> {to} nft={auc_denom} prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::IbcRecv {
                channel,
                seq,
                asset,
                amount,
                sender,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let st = get_status(&client, &self.rpc).await?;
                let anchor = hex_decode_32(&st.anchor_root).map_err(|e| anyhow!("{e}"))?;
                let asset_id = asset_id_from_denom(asset);
                let out_note = PqNote::new(
                    asset_id,
                    *amount,
                    wf.next_address().map_err(|e| anyhow!("{e}"))?,
                    random_32(),
                );
                let plan = PqTransactionPlan {
                    epoch: st.epoch,
                    spends: vec![],
                    outputs: vec![out_note.clone()],
                    swaps: vec![],
                    external_flows: vec![ExternalValueFlow::IbcV1Mint {
                        channel_id: channel.clone(),
                        packet_seq: *seq,
                        denom: asset.clone(),
                        asset_id,
                        amount: *amount,
                        sender: sender.clone(),
                    }],
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &[], &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.record_note(asset, out_note, res.first_output_pos);
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq ibc-recv] OK height={} epoch={} channel={channel} seq={seq} minted={amount} {asset} pos={} prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, res.first_output_pos, pm.prove_ms, res.block_ms
                );
            }
            PqSubcmd::IbcWithdraw {
                channel,
                to,
                asset,
                amount,
                fee,
            } => {
                let mut wf = PqWalletFile::load(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                let sk = wf.spend_key().map_err(|e| anyhow!("{e}"))?;
                let st = get_status(&client, &self.rpc).await?;
                let needed = amount.saturating_add(*fee);
                let (spends, spent_idxs, total_in) =
                    wf.select_notes(asset, needed).map_err(|e| anyhow!("{e}"))?;
                let mut anchor = [0u8; 32];
                let mut epoch = 0u64;
                let mut witnesses = Vec::with_capacity(spends.len());
                for sp in &spends {
                    let (a, ep, path) = get_witness(&client, &self.rpc, sp.position).await?;
                    anchor = a;
                    epoch = ep;
                    witnesses.push(path);
                }
                let asset_id = asset_id_from_denom(asset);
                let mut outputs = Vec::new();
                let change = total_in - needed;
                let change_note = if change > 0 {
                    let cn = PqNote::new(
                        asset_id,
                        change,
                        wf.next_address().map_err(|e| anyhow!("{e}"))?,
                        random_32(),
                    );
                    outputs.push(cn.clone());
                    Some(cn)
                } else {
                    None
                };
                let mut flows = vec![ExternalValueFlow::IbcV1Withdrawal {
                    channel_id: channel.clone(),
                    denom: asset.clone(),
                    asset_id,
                    amount: *amount,
                    destination_address: to.clone(),
                    return_address: sk.address(0).to_penumbra2_string(),
                    timeout_revision_number: 1,
                    timeout_height: st.height + 1_000,
                    timeout_timestamp: 0,
                    memo: String::new(),
                }];
                if *fee > 0 {
                    flows.push(ExternalValueFlow::Fee {
                        asset_id,
                        amount: *fee,
                    });
                }
                let plan = PqTransactionPlan {
                    epoch,
                    spends,
                    outputs,
                    swaps: vec![],
                    external_flows: flows,
                };
                let (tx, pm) = PqTxProver::with_profile(profile)
                    .prove_tx_with_witnesses(&plan, anchor, &witnesses, &sk)
                    .map_err(|e| anyhow!("{e}"))?;
                let res = submit_tx(&client, &self.rpc, &tx).await?;
                wf.mark_spent(&spent_idxs);
                if let Some(cn) = change_note {
                    wf.record_note(asset, cn, res.first_output_pos);
                }
                wf.save(&wallet_path).map_err(|e| anyhow!("{e}"))?;
                println!(
                    "[pcli pq ibc-withdraw] OK height={} epoch={} channel={channel} to={to} amount={amount} {asset} prove={:.1}ms block={:.1}ms ({profile:?})",
                    res.height, res.epoch, pm.prove_ms, res.block_ms
                );
            }
        }
        Ok(())
    }
}
