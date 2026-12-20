#!/usr/bin/env bash
set -euo pipefail

PENUMBRA_DIR="${PENUMBRA_DIR:-/home/alice/rotko/penumbra}"
LIGERITO_DIR="${LIGERITO_DIR:-/steam/rotko/ligerito}"
WITH_SOAK=0

for arg in "$@"; do
  case "$arg" in
    --with-soak) WITH_SOAK=1 ;;
    -h|--help)
      echo "Usage: $0 [--with-soak]"
      echo "Runs offline verification suites for Ligerito and Penumbra v2 (pinned Rust 1.91.0)."
      exit 0
      ;;
    *)
      echo "Unknown argument: $arg" >&2
      exit 2
      ;;
  esac
done

RESULTS=()
OVERALL=0

run_step() {
  local name="$1"
  shift
  echo
  echo "================================================================"
  echo ">>> ${name}"
  echo "================================================================"
  local t0 t1 elapsed status
  t0=$(date +%s)
  if "$@"; then
    status="PASS"
  else
    status="FAIL"
    OVERALL=1
  fi
  t1=$(date +%s)
  elapsed=$((t1 - t0))
  RESULTS+=("$(printf '%-46s %-6s %4ss' "$name" "$status" "$elapsed")")
}

# 1. Ligerito workspace checks
if [ -d "$LIGERITO_DIR" ]; then
  run_step "ligerito --lib (postcard-serde)" \
    bash -c "cd '$LIGERITO_DIR' && cargo test --offline --release -p ligerito --lib --features postcard-serde"
  run_step "ligerito no_std verifier-only check" \
    bash -c "cd '$LIGERITO_DIR' && cargo check --offline -p ligerito --no-default-features --features verifier-only"
  run_step "ligerito-binary-fields --lib" \
    bash -c "cd '$LIGERITO_DIR' && cargo test --offline --release -p ligerito-binary-fields --lib"
  run_step "ligerito-wots --lib" \
    bash -c "cd '$LIGERITO_DIR' && cargo test --offline --release -p ligerito-wots --lib"
  if [ -d "$LIGERITO_DIR/ligerito-vm" ]; then
    run_step "ligerito-vm tests" \
      bash -c "cd '$LIGERITO_DIR' && cargo test --offline --release -p ligerito-vm"
  fi
else
  RESULTS+=("$(printf '%-46s %-6s %5s' 'ligerito (skipped: dir not found)' 'SKIP' '-')")
fi

# 2. Penumbra workspace checks (run from inside PENUMBRA_DIR so rust-toolchain.toml 1.91.0 applies)
run_step "penumbra-pq-pool --lib" \
  bash -c "cd '$PENUMBRA_DIR' && cargo test --offline --release -p penumbra-pq-pool --lib"

run_step "penumbra-consensus-simplex --lib (4 threads)" \
  bash -c "cd '$PENUMBRA_DIR' && cargo test --offline --release -p penumbra-consensus-simplex --lib -- --test-threads=4"

run_step "pd --lib (1.91.0)" \
  bash -c "cd '$PENUMBRA_DIR' && cargo test --offline --release -p pd --lib"

# 3. Optional live shadow-mainnet soak & chaos drill
if [ "$WITH_SOAK" -eq 1 ]; then
  run_step "pd release binary build" \
    bash -c "cd '$PENUMBRA_DIR' && cargo build --offline --release -p pd --bin pd"
  run_step "shadow-mainnet 12-process soak & chaos" \
    bash "$PENUMBRA_DIR/scripts/soak-shadow-mainnet.sh"
fi

echo
echo "================================================================"
echo "AUDIT SUITE SUMMARY"
echo "================================================================"
for row in "${RESULTS[@]}"; do
  echo "$row"
done
echo "================================================================"

exit "$OVERALL"
