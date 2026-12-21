# Penumbra v2 Operator & Validator Guide

Welcome to the operator handbook for **Penumbra v2 (`penumbra-2`)** — the
post-quantum shielded pool and Simplex BFT consensus stack (replacing CometBFT,
Ed25519 consensus votes, and Groth16 circuits with Ligerito HVZK proofs,
Vision-4 over $\mathbb{F}_{2^{128}}$, ZODA erasure-coded DA, and `PQ3`
transport).

> **Unaudited Engineering Testnet:** `penumbra2-testnet` is an active public
> testnet for operator drills and third-party audit preparation. Do **not**
> deposit real mainnet value. Mainnet activation requires `Qrom128`
> (`AdmissionPolicy::Release128`), independent third-party cryptographic and
> distributed-systems audit sign-off, and multi-operator ceremonies.

## Companion Sites

- **Protocol Specification:** [`https://protocol.penumbra.fi`](https://protocol.penumbra.fi)
- **Engineering Blog:** [`https://blog.penumbra.fi`](https://blog.penumbra.fi)
- **Testnet Web UI:** [`https://testnet.penumbra.fi`](https://testnet.penumbra.fi)
- **Live PQ RPC / Status:** [`https://pq.penumbra2.rotko.net/status`](https://pq.penumbra2.rotko.net/status)
- **Source & Releases:** [`https://github.com/penumbrafi/penumbra`](https://github.com/penumbrafi/penumbra/releases)

## How This Guide Is Organized

| Section | Audience | What You'll Do |
|---|---|---|
| [Install `pd` & `pcli`](./testnet/install.md) | Everyone | Download verified portable Linux tarballs (`SHA256SUMS.txt`) or build standalone from source via crates.io |
| [Join as a Validator](./testnet/join_validator.md) | Testnet Validators | Provision hardware, generate Bonsai-160 + Ed25519 KMS keys, configure PQ3 P2P ports, systemd, and runtime caps |
| [Validator Migration Guide](./migration/mainnet_validators.md) | Mainnet Validators | Execute the continuous-height `penumbra-1 → penumbra-2` upgrade without resetting genesis or breaking IBC v1 |
| [User Turnstile Migration](./migration/users.md) | Holders / Wallets | Migrate legacy `penumbra-1` notes into `penumbra-2` through the rolling turnstile |
| [External KMS & 67-of-100 Custody](./custody/kms_and_threshold.md) | Security Ops | Operate isolated `pd kms-signer`, `pd custody-node`, and keyless `pd custody-coordinator` daemons |
