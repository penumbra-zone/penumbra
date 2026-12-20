#!/usr/bin/env bash
set -euo pipefail

PENUMBRA_DIR="${PENUMBRA_DIR:-/home/alice/rotko/penumbra}"
PD_BIN="${PD_BIN:-$PENUMBRA_DIR/target/release/pd}"
REPORT_PATH=""

while [ "$#" -gt 0 ]; do
  case "$1" in
    --pd-bin) PD_BIN="$2"; shift 2 ;;
    --report) REPORT_PATH="$2"; shift 2 ;;
    -h|--help)
      echo "Usage: $0 [--pd-bin PATH] [--report PATH]"
      echo "Runs a 12-process shadow-mainnet soak & chaos drill:"
      echo "  - 4 isolated pd kms-signer daemons (zero Ed25519 keys in pd)"
      echo "  - 3 isolated pd custody-node daemons + 1 keyless pd custody-coordinator (pinned manifest)"
      echo "  - 4 isolated pd simplex-start nodes (PENUMBRA_MAINNET_MODE=1, PQ3 P2P, --epoch-upper-depth 1)"
      echo "Verifies: quorum parity, KMS headers, pinned custody, SIGKILL+BlockSync, epoch rollover, 4/4 upgrade."
      exit 0
      ;;
    *)
      echo "Unknown argument: $1" >&2
      exit 2
      ;;
  esac
done

if [ ! -x "$PD_BIN" ]; then
  echo "ERROR: pd binary not executable at $PD_BIN" >&2
  exit 1
fi

command -v python3 >/dev/null || { echo "ERROR: python3 required" >&2; exit 1; }
command -v curl >/dev/null || { echo "ERROR: curl required" >&2; exit 1; }

WORKDIR="$(mktemp -d -t penumbra2-soak-XXXXXX)"
if [ -z "$REPORT_PATH" ]; then
  REPORT_PATH="$WORKDIR/soak_report.json"
fi

PIDS_KMS=()
PIDS_CUSTODY=()
PID_COORD=""
PIDS_VAL=("" "" "" "")

cleanup() {
  local rc=$?
  set +e
  for pid in "${PIDS_VAL[@]}"; do
    [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null || true
  done
  [ -n "$PID_COORD" ] && kill -9 "$PID_COORD" 2>/dev/null || true
  for pid in "${PIDS_CUSTODY[@]}"; do
    [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null || true
  done
  for pid in "${PIDS_KMS[@]}"; do
    [ -n "$pid" ] && kill -9 "$pid" 2>/dev/null || true
  done
  wait 2>/dev/null || true
  if [ "$rc" -ne 0 ]; then
    echo "SOAK FAILED (exit $rc). Logs kept in $WORKDIR" >&2
    for f in "$WORKDIR"/val*.log "$WORKDIR"/coord.log "$WORKDIR"/kms*.log; do
      [ -f "$f" ] && { echo "--- tail $f ---" >&2; tail -n 15 "$f" >&2; }
    done
  else
    echo "Cleaning up $WORKDIR (report saved at $REPORT_PATH)"
    if [[ "$REPORT_PATH" == "$WORKDIR"/* ]]; then
      cp "$REPORT_PATH" /tmp/penumbra2-soak-report-latest.json
      echo "Copied report to /tmp/penumbra2-soak-report-latest.json"
    fi
    rm -rf "$WORKDIR"
  fi
  exit "$rc"
}
trap cleanup EXIT

# Allocate 20 distinct ephemeral loopback ports via python3.
mapfile -t PORTS < <(python3 -c '
import socket
socks = []
for _ in range(20):
    s = socket.socket()
    s.bind(("127.0.0.1", 0))
    socks.append(s)
for s in socks:
    print(s.getsockname()[1])
    s.close()
')

KMS_PORTS=("${PORTS[0]}" "${PORTS[1]}" "${PORTS[2]}" "${PORTS[3]}")
CUSTODY_PORTS=("${PORTS[4]}" "${PORTS[5]}" "${PORTS[6]}")
COORD_PORT="${PORTS[7]}"
P2P_PORTS=("${PORTS[8]}" "${PORTS[9]}" "${PORTS[10]}" "${PORTS[11]}")
GRPC_PORTS=("${PORTS[12]}" "${PORTS[13]}" "${PORTS[14]}" "${PORTS[15]}")
RPC_PORTS=("${PORTS[16]}" "${PORTS[17]}" "${PORTS[18]}" "${PORTS[19]}")

CHAIN_ID="penumbra2-soak"
CUSTODY_TOKEN="soak-custody-token-012345"
KMS_TOKEN="soak-kms-token-012345"
GENESIS_MS="$(python3 -c 'import time; print(int(time.time()*1000) + 2500)')"
PEERS="127.0.0.1:${P2P_PORTS[0]},127.0.0.1:${P2P_PORTS[1]},127.0.0.1:${P2P_PORTS[2]},127.0.0.1:${P2P_PORTS[3]}"

echo "=== [1/6] Generating isolated PQ validator keys, KMS keys, and pinned custody manifest ==="
PUB_ENTRIES=()
for i in 0 1 2 3; do
  PUB_JSON="$("$PD_BIN" pq-keygen --validator-id "$i" --seed-out "$WORKDIR/val${i}.seed" --epoch-upper-depth 1)"
  PUB_ENTRIES+=("$PUB_JSON")
done
printf '[%s,%s,%s,%s]\n' "${PUB_ENTRIES[0]}" "${PUB_ENTRIES[1]}" "${PUB_ENTRIES[2]}" "${PUB_ENTRIES[3]}" > "$WORKDIR/validators-public.json"

KMS_KEYS_JSON="["
for i in 0 1 2 3; do
  KMS_PK="$("$PD_BIN" kms-keygen --key-file "$WORKDIR/kms${i}.key")"
  [ "$i" -gt 0 ] && KMS_KEYS_JSON+=","
  KMS_KEYS_JSON+="{\"kms_url\":\"http://127.0.0.1:${KMS_PORTS[$i]}\",\"pubkey_hex\":\"${KMS_PK}\",\"voting_power\":100,\"name\":\"soak-val-${i}\"}"
done
KMS_KEYS_JSON+="]"
echo "$KMS_KEYS_JSON" > "$WORKDIR/validator-kms-keys.json"

CUSTODY_OPS=()
for i in 0 1 2; do
  OP_JSON="$("$PD_BIN" custody-keygen \
    --signer-index "$i" \
    --share-file "$WORKDIR/custody${i}.share" \
    --url "http://127.0.0.1:${CUSTODY_PORTS[$i]}" \
    --operator-name "soak-op-${i}" \
    --backend zcash-pq-bonsai \
    --network test)"
  CUSTODY_OPS+=("$OP_JSON")
done
cat > "$WORKDIR/custody-manifest.json" <<EOF
{
  "custody_epoch": 1,
  "backend": "zcash-pq-bonsai",
  "network": "test",
  "threshold": 2,
  "operators": [
    ${CUSTODY_OPS[0]},
    ${CUSTODY_OPS[1]},
    ${CUSTODY_OPS[2]}
  ]
}
EOF

echo "=== [2/6] Launching 4 KMS signers + 3 custody nodes + 1 keyless coordinator ==="
for i in 0 1 2 3; do
  PENUMBRA_KMS_RPC_TOKEN="$KMS_TOKEN" "$PD_BIN" kms-signer \
    --bind "127.0.0.1:${KMS_PORTS[$i]}" \
    --key-file "$WORKDIR/kms${i}.key" \
    --watermark-file "$WORKDIR/kms${i}.watermark.json" \
    --chain-id "$CHAIN_ID" >"$WORKDIR/kms${i}.log" 2>&1 &
  PIDS_KMS+=("$!")
done

for i in 0 1 2; do
  PENUMBRA_CUSTODY_RPC_TOKEN="$CUSTODY_TOKEN" "$PD_BIN" custody-node \
    --signer-index "$i" \
    --bind "127.0.0.1:${CUSTODY_PORTS[$i]}" \
    --share-file "$WORKDIR/custody${i}.share" \
    --backend zcash-pq-bonsai \
    --network test \
    --epoch 1 >"$WORKDIR/custody${i}.log" 2>&1 &
  PIDS_CUSTODY+=("$!")
done

PENUMBRA_CUSTODY_RPC_TOKEN="$CUSTODY_TOKEN" "$PD_BIN" custody-coordinator \
  --bind "127.0.0.1:${COORD_PORT}" \
  --manifest "$WORKDIR/custody-manifest.json" >"$WORKDIR/coord.log" 2>&1 &
PID_COORD="$!"

# Wait for coordinator /info quorum_ready == true.
for _ in $(seq 1 40); do
  if curl -sf -H "Authorization: Bearer $CUSTODY_TOKEN" "http://127.0.0.1:${COORD_PORT}/info" | grep -q '"quorum_ready":true'; then
    break
  fi
  sleep 0.25
done
curl -sf -H "Authorization: Bearer $CUSTODY_TOKEN" "http://127.0.0.1:${COORD_PORT}/info" | grep -q '"quorum_ready":true'

start_validator() {
  local i="$1"
  PENUMBRA_MAINNET_MODE=1 \
  PENUMBRA_CUSTODY_RPC_URL="http://127.0.0.1:${COORD_PORT}" \
  PENUMBRA_CUSTODY_RPC_TOKEN="$CUSTODY_TOKEN" \
  PENUMBRA_VALIDATOR_KEYS_FILE="$WORKDIR/validator-kms-keys.json" \
  PENUMBRA_KMS_RPC_TOKEN="$KMS_TOKEN" \
  "$PD_BIN" simplex-start \
    --home "$WORKDIR/val${i}" \
    --chain-id "$CHAIN_ID" \
    --grpc-bind "127.0.0.1:${GRPC_PORTS[$i]}" \
    --pq-rpc-bind "127.0.0.1:${RPC_PORTS[$i]}" \
    --slot-ms 500 \
    --nullify-timeout-ms 450 \
    --validator-index "$i" \
    --p2p-bind "127.0.0.1:${P2P_PORTS[$i]}" \
    --peers "$PEERS" \
    --validator-seed-file "$WORKDIR/val${i}.seed" \
    --validators-public-file "$WORKDIR/validators-public.json" \
    --zoda-k 2 \
    --genesis-unix-ms "$GENESIS_MS" \
    --epoch-upper-depth 1 >>"$WORKDIR/val${i}.log" 2>&1 &
  PIDS_VAL[$i]="$!"
}

echo "=== [3/6] Launching 4 isolated mainnet-mode Simplex validators (remote KMS + pinned custody) ==="
for i in 0 1 2 3; do
  start_validator "$i"
done

wait_height() {
  local idx="$1"
  local target="$2"
  local timeout_s="$3"
  local deadline=$(( $(date +%s) + timeout_s ))
  while [ "$(date +%s)" -lt "$deadline" ]; do
    local h
    h="$(curl -sf "http://127.0.0.1:${RPC_PORTS[$idx]}/status" | python3 -c 'import sys,json; print(json.load(sys.stdin)["height"])' 2>/dev/null || echo 0)"
    if [ "${h:-0}" -ge "$target" ]; then
      return 0
    fi
    sleep 0.5
  done
  echo "ERROR: val${idx} failed to reach height ${target} within ${timeout_s}s" >&2
  return 1
}

check_parity_and_faults() {
  local min_h="$1"
  python3 - "$min_h" "${RPC_PORTS[0]}" "${RPC_PORTS[1]}" "${RPC_PORTS[2]}" "${RPC_PORTS[3]}" <<'PY'
import sys, json, urllib.request
min_h = int(sys.argv[1])
ports = sys.argv[2:]
statuses = []
for p in ports:
    st = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{p}/upgrade/status", timeout=3).read())
    fl = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{p}/consensus/faults", timeout=3).read())
    assert fl["count"] == 0, f"port {p} reported faults: {fl}"
    assert st["height"] >= min_h, f"port {p} height {st['height']} < {min_h}"
    statuses.append(st)
# Compare app_hash at common minimum height via /ibc/v1/signed_header when available.
common_h = min(s["height"] for s in statuses)
headers = []
for p in ports:
    hd = json.loads(urllib.request.urlopen(f"http://127.0.0.1:{p}/ibc/v1/signed_header?height={common_h}", timeout=3).read())
    headers.append(hd)
app_hashes = {h["app_hash"] for h in headers}
assert len(app_hashes) == 1, f"app_hash divergence at height {common_h}: {app_hashes}"
print(f"PARITY_OK height={common_h} app_hash={next(iter(app_hashes))[:16]}... app_version={statuses[0]['app_version']} faults=0")
PY
}

# Wait until all 4 validators reach height >= 8
for i in 0 1 2 3; do
  wait_height "$i" 8 45
done
PHASE1_SUMMARY="$(check_parity_and_faults 8)"
echo "Phase 1: $PHASE1_SUMMARY"

# Verify external pinned PQ custody address via validator 0
ZPQ_ADDR="$(curl -sf "http://127.0.0.1:${RPC_PORTS[0]}/escrow/zcash-address?recipient=soak-alice" | python3 -c 'import sys,json; print(json.load(sys.stdin)["unified_address"])')"
[[ "$ZPQ_ADDR" == zpqtest1* ]] || { echo "ERROR: unexpected custody address: $ZPQ_ADDR" >&2; exit 1; }
echo "Pinned PQ custody address OK: $ZPQ_ADDR"

# Verify KMS signed header & watermark advanced
KMS0_H="$(curl -sf -H "Authorization: Bearer $KMS_TOKEN" "http://127.0.0.1:${KMS_PORTS[0]}/pubkey" | python3 -c 'import sys,json; print(json.load(sys.stdin)["last_signed_height"])')"
[ "$KMS0_H" -ge 8 ] || { echo "ERROR: KMS0 last_signed_height=$KMS0_H < 8" >&2; exit 1; }
echo "Remote KMS0 watermark OK: last_signed_height=$KMS0_H"

echo "=== [4/6] Chaos: SIGKILL val0, advance >=6 blocks on val1..3, restart & verify BlockSync ==="
kill -9 "${PIDS_VAL[0]}" 2>/dev/null || true
wait "${PIDS_VAL[0]}" 2>/dev/null || true
PIDS_VAL[0]=""

H_BEFORE="$(curl -sf "http://127.0.0.1:${RPC_PORTS[1]}/status" | python3 -c 'import sys,json; print(json.load(sys.stdin)["height"])')"
TARGET_AFTER_KILL=$((H_BEFORE + 6))
wait_height 1 "$TARGET_AFTER_KILL" 45

start_validator 0
# Wait for val0 to catch up via BlockSync AND advance onto fresh tip blocks above the KMS watermark.
TARGET_LIVE_TIP=$((TARGET_AFTER_KILL + 2))
for i in 0 1 2 3; do
  wait_height "$i" "$TARGET_LIVE_TIP" 45
done
PHASE2_SUMMARY="$(check_parity_and_faults "$TARGET_LIVE_TIP")"
echo "Phase 2 (SIGKILL + BlockSync): $PHASE2_SUMMARY"

echo "=== [5/6] Waiting for Bonsai EpochTree rollover (views_per_epoch=64 at depth 1) ==="
deadline=$(( $(date +%s) + 90 ))
EPOCH_ROLLED=0
while [ "$(date +%s)" -lt "$deadline" ]; do
  VIEW0="$(curl -sf "http://127.0.0.1:${RPC_PORTS[0]}/status" | python3 -c 'import sys,json; print(json.load(sys.stdin)["view"])' 2>/dev/null || echo 0)"
  if [ "${VIEW0:-0}" -ge 68 ]; then
    EPOCH_ROLLED=1
    break
  fi
  sleep 1
done
[ "$EPOCH_ROLLED" -eq 1 ] || { echo "ERROR: Bonsai epoch rollover did not reach view >= 68 within 90s" >&2; exit 1; }
H_EPOCH="$(curl -sf "http://127.0.0.1:${RPC_PORTS[0]}/status" | python3 -c 'import sys,json; print(json.load(sys.stdin)["height"])')"
PHASE3_SUMMARY="$(check_parity_and_faults "$H_EPOCH")"
echo "Phase 3 (Bonsai epoch rollover, view=$VIEW0): $PHASE3_SUMMARY"

echo "=== [6/6] Coordinated 4/4 continuous-height pd migrate simplex-upgrade (--target-app-version 13) ==="
for i in 0 1 2 3; do
  kill -TERM "${PIDS_VAL[$i]}" 2>/dev/null || true
done
sleep 1
for i in 0 1 2 3; do
  kill -9 "${PIDS_VAL[$i]}" 2>/dev/null || true
  wait "${PIDS_VAL[$i]}" 2>/dev/null || true
  PIDS_VAL[$i]=""
done

for i in 0 1 2 3; do
  "$PD_BIN" migrate --home "$WORKDIR/val${i}" --force simplex-upgrade --target-app-version 13 >>"$WORKDIR/migrate${i}.log" 2>&1
done

POST_ROOT="$(python3 - "$WORKDIR" <<'PY'
import sys, json
w = sys.argv[1]
roots = []
for i in range(4):
    r = json.load(open(f"{w}/val{i}/upgrade_receipt.json"))
    assert r["post_app_version"] == 13, r
    roots.append(r["post_upgrade_root_hash"])
assert len(set(roots)) == 1, f"upgrade root mismatch: {roots}"
print(roots[0])
PY
)"
echo "4/4 identical post_upgrade_root_hash: $POST_ROOT"

# Restart all 4 validators post-upgrade and verify advancement at app_version=13!
H_PRE_UP="$(python3 -c "import json; print(json.load(open('$WORKDIR/val0/upgrade_receipt.json'))['pre_upgrade_height'])")"
TARGET_POST_UP=$((H_PRE_UP + 4))
for i in 0 1 2 3; do
  start_validator "$i"
done
for i in 0 1 2 3; do
  wait_height "$i" "$TARGET_POST_UP" 45
done
PHASE4_SUMMARY="$(check_parity_and_faults "$TARGET_POST_UP")"
UP_VER="$(curl -sf "http://127.0.0.1:${RPC_PORTS[0]}/upgrade/status" | python3 -c 'import sys,json; print(json.load(sys.stdin)["app_version"])')"
[ "$UP_VER" -eq 13 ] || { echo "ERROR: expected app_version=13 post-upgrade, got $UP_VER" >&2; exit 1; }
echo "Phase 4 (post-upgrade): $PHASE4_SUMMARY"

python3 - "$REPORT_PATH" "$CHAIN_ID" "$ZPQ_ADDR" "$KMS0_H" "$VIEW0" "$POST_ROOT" "$TARGET_POST_UP" "$PHASE1_SUMMARY" "$PHASE2_SUMMARY" "$PHASE3_SUMMARY" "$PHASE4_SUMMARY" <<'PY'
import sys, json, time
out = {
    "timestamp_unix": int(time.time()),
    "result": "PASS",
    "chain_id": sys.argv[2],
    "custody_address": sys.argv[3],
    "kms0_watermark_phase1": int(sys.argv[4]),
    "bonsai_rollover_view": int(sys.argv[5]),
    "post_upgrade_root_hash": sys.argv[6],
    "final_height": int(sys.argv[7]),
    "post_app_version": 13,
    "phases": {
        "phase1_quorum_parity": sys.argv[8],
        "phase2_sigkill_blocksync": sys.argv[9],
        "phase3_bonsai_epoch_rollover": sys.argv[10],
        "phase4_continuous_upgrade": sys.argv[11],
    },
}
with open(sys.argv[1], "w") as f:
    json.dump(out, f, indent=2)
print(json.dumps(out, indent=2))
PY
