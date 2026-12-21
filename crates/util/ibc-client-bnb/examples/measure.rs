//! Deliverable 11: message sizes (prost-encoded) and verification time, on recorded vectors.
//!   cargo run --release --example measure [-- <fuzz-seed-dir>]
#[path = "../tests/common/mod.rs"]
mod common;
use penumbra_ibc_client_bnb::types::Header;
use penumbra_ibc_client_bnb::verify::verify_header;
use common::*;
use prost::Message;
use std::time::Instant;

fn seg(c: &Chain, head: u64) -> penumbra_ibc_client_bnb::types::FinalizedSegment {
    c.segment(head, c.finality_len(head))
}

fn time_it(c: &Chain, msg: &Header, iters: u32) -> f64 {
    let cs = c.client_state();
    let tr = c.trusted_consensus_state();
    let now = c.now_after(rpc_ms(c.json(c.target)));
    verify_header(&cs, &tr, msg, now).unwrap();
    let t = Instant::now();
    for _ in 0..iters {
        std::hint::black_box(verify_header(&cs, &tr, std::hint::black_box(msg), now).unwrap());
    }
    t.elapsed().as_secs_f64() * 1000.0 / iters as f64
}

fn main() {
    let seed_dir = std::env::args().nth(1);
    println!("| chain | message | segments | headers | bytes (prost) | verify ms (release, mean) |");
    println!("|---|---|---|---|---|---|");
    let mut extrap = vec![];
    for name in ["chapel", "mainnet"] {
        let c = chain(name);
        let s0 = c.set_bytes(c.prev_epoch);
        let one = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0])]);
        let two = c.header_msg(c.trusted_height, &s0, &s0, vec![seg(&c, c.epochs[0]), seg(&c, c.epochs[1]), seg(&c, c.target)]);
        for (label, m) in [("1 epoch (E1-5 -> E1)", &one), ("2 boundaries (E1-5 -> E1 -> E2 -> E2+200)", &two)] {
            let hs: usize = m.segments.iter().map(|s| s.headers.len()).sum();
            println!(
                "| {name} | {label} | {} | {hs} | {} | {:.2} |",
                m.segments.len(),
                m.encoded_len(),
                time_it(&c, m, 20)
            );
        }
        if let Some(d) = &seed_dir {
            std::fs::write(format!("{d}/{name}_two"), two.encode_to_vec()).unwrap();
            std::fs::write(format!("{d}/{name}_one"), one.encode_to_vec()).unwrap();
        }
        // extrapolation: per-epoch segment cost measured from the two recorded epoch segments
        let e_seg: Vec<usize> = c.epochs.iter().map(|&e| Header { segments: vec![seg(&c, e)], ..Default::default() }.encoded_len()).collect();
        let per_epoch = e_seg.iter().sum::<usize>() as f64 / e_seg.len() as f64;
        let t_seg = Header { segments: vec![seg(&c, c.target)], ..Default::default() }.encoded_len() as f64;
        let fixed = Header { trusted_height: c.trusted_height, trusted_announced_validators: s0.clone(), ..Default::default() }.encoded_len() as f64;
        let interval_ms = 450.0; // fork table, Fermi+ (verified ~450 ms on both chains, params.json)
        let epochs_per_hour = 3_600_000.0 / (1000.0 * interval_ms);
        let ms_one = time_it(&c, &one, 20);
        for hours in [1.0f64, 24.0] {
            let n = (epochs_per_hour * hours).ceil();
            let bytes = fixed + n * per_epoch + t_seg;
            extrap.push(format!(
                "| {name} | {hours} h | {n} | {:.0} | {:.1} | {:.0} | ~{:.0} |",
                per_epoch,
                bytes / 1024.0,
                (bytes / (96.0 * 1024.0)).ceil(),
                n * ms_one
            ));
        }
    }
    println!();
    println!("| chain | gap | epoch segments | bytes/epoch segment | total KiB | 96 KiB txs | verify ms (extrapolated) |");
    println!("|---|---|---|---|---|---|---|");
    for l in extrap {
        println!("{l}");
    }
}
