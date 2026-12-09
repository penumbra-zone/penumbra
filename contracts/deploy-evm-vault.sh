#!/usr/bin/env bash
set -euo pipefail

# Deploy PenumbraV2BridgeVault.sol to BNB Smart Chain Testnet (default, chainId=97)
# or any EVM testnet (Base Sepolia, Arbitrum Sepolia, Ethereum Sepolia).
#
# Usage:
#   DEPLOYER_PRIVATE_KEY=0x... ./deploy-evm-vault.sh [bsc-testnet|base-sepolia|arb-sepolia|eth-sepolia]
#
# Optional:
#   GUARDIAN_ADDRESS=0x...   (defaults to deployer address)
#   RPC_URL=https://...      (overrides default public testnet RPC)

NETWORK="${1:-bsc-testnet}"

case "$NETWORK" in
  bsc-testnet)
    DEFAULT_RPC="https://data-seed-prebsc-1-s1.bnbchain.org:8545"
    CHAIN_ID=97
    ;;
  base-sepolia)
    DEFAULT_RPC="https://sepolia.base.org"
    CHAIN_ID=84532
    ;;
  arb-sepolia)
    DEFAULT_RPC="https://sepolia-rollup.arbitrum.io/rpc"
    CHAIN_ID=421614
    ;;
  eth-sepolia)
    DEFAULT_RPC="https://ethereum-sepolia-rpc.publicnode.com"
    CHAIN_ID=11155111
    ;;
  *)
    echo "Unknown network: $NETWORK (expected: bsc-testnet | base-sepolia | arb-sepolia | eth-sepolia)" >&2
    exit 1
    ;;
esac

RPC="${RPC_URL:-$DEFAULT_RPC}"
SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"

if [[ -z "${DEPLOYER_PRIVATE_KEY:-}" ]]; then
  echo "Error: set DEPLOYER_PRIVATE_KEY=0x... (funded with testnet native gas on $NETWORK)" >&2
  exit 1
fi

echo "==> Compiling PenumbraV2BridgeVault.sol..."
solc --optimize --bin --abi "$SCRIPT_DIR/PenumbraV2BridgeVault.sol" -o "$SCRIPT_DIR/build" --overwrite

BYTECODE="0x$(cat "$SCRIPT_DIR/build/PenumbraV2BridgeVault.bin")"
DEPLOYER="$(cast wallet address --private-key "$DEPLOYER_PRIVATE_KEY")"
GUARDIAN="${GUARDIAN_ADDRESS:-$DEPLOYER}"
CONSTRUCTOR_ARGS="$(cast abi-encode "constructor(address)" "$GUARDIAN" | sed 's/^0x//')"

echo "==> Deploying PenumbraV2BridgeVault to $NETWORK (chainId=$CHAIN_ID, rpc=$RPC)"
echo "    Deployer: $DEPLOYER"
echo "    Guardian: $GUARDIAN"

cast send \
  --rpc-url "$RPC" \
  --private-key "$DEPLOYER_PRIVATE_KEY" \
  --create "${BYTECODE}${CONSTRUCTOR_ARGS}"
