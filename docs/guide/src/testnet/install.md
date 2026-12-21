# Install `pd` & `pcli`

Portable `x86_64-unknown-linux-gnu` binaries are built with
`-C target-cpu=x86-64-v2` so they run reliably across standard validator CPUs
without requiring AVX-512.

## Option 1: Download Pre-Release Binaries (Recommended)

Fetch the latest testnet pre-release from GitHub and **always verify
`SHA256SUMS.txt`** before installing:

```bash
VER="testnet-2026-12-21"
BASE="https://github.com/penumbrafi/penumbra/releases/download/${VER}"

curl -fsSLO "${BASE}/penumbra2-pd-${VER}-x86_64-unknown-linux-gnu.tar.gz"
curl -fsSLO "${BASE}/penumbra2-pcli-${VER}-x86_64-unknown-linux-gnu.tar.gz"
curl -fsSLO "${BASE}/SHA256SUMS.txt"

sha256sum -c SHA256SUMS.txt

tar -xzf "penumbra2-pd-${VER}-x86_64-unknown-linux-gnu.tar.gz"
tar -xzf "penumbra2-pcli-${VER}-x86_64-unknown-linux-gnu.tar.gz"
sudo install -m 0755 pd pcli /usr/local/bin/

pd --version
pcli --version
```

> **Note:** Testnet pre-releases use non-SemVer `testnet-YYYY-MM-DD` tags so
> they remain clearly separated from audited production mainnet releases.

## Option 2: Build Standalone from Source

`ligerito 0.10.0` and `frostito 0.9.0` are published on crates.io, so `pd` and
`pcli` build standalone on pinned Rust `1.91.0` (`rust-toolchain.toml`) with
zero sibling repo checkouts:

```bash
git clone -b penumbra2pqpool https://github.com/penumbrafi/penumbra.git
cd penumbra

# Portable binary (safe across mixed validator fleets):
RUSTFLAGS="-C target-cpu=x86-64-v2" cargo build --release -p pd -p pcli

# Or host-tuned binary (fastest Ligerito proving/verification on your own CPU):
RUSTFLAGS="-C target-cpu=native" cargo build --release -p pd -p pcli
```

Optional zkVM poker escrow routes are disabled by default and gated behind
`--features poker-escrow`.

## Verify Build Reproducibility / Formal Proofs (Optional)

To verify the standalone zero-`sorry` Lean 4 formal verification suite
covering `tx_circuit.rs`, `gadgets.rs`, Simplex BFT accountable safety, and
turnstile admission invariants:

```bash
cd fv
lake build
lake env lean PenumbraV2/AxiomCheck.lean
```
