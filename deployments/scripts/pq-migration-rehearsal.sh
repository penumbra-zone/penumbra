#!/usr/bin/env bash
# Local rehearsal of the penumbra-1 -> penumbra-2 migration on one `pd simplex-start` node:
#   v1 burn (pcli tx withdraw on the migration channel) -> consensus mint on v2 ->
#   pcli pq sync -> spend the migrated note -> restart pd -> second migration -> spend again.
#
#   cargo build --release -p pd -p pcli
#   MAINNET=1 deployments/scripts/pq-migration-rehearsal.sh     # mainnet policy (Qrom128, no devnet routes)
#
# Uses ports 18080 (gRPC) and 26757 (PQ RPC). The genesis test wallet is the test_keys seed phrase.
set -euo pipefail
R=${R:-$(cd "$(dirname "$0")/../.." && pwd)/target/release}
W=${W:-$(mktemp -d)/pq-migration-rehearsal}
CHAIN=${CHAIN:-penumbra-local-pq}
GRPC=127.0.0.1:18080; PQ=http://127.0.0.1:26757
PHRASE="comfort ten front cycle churn burger oak absent rice ice urge result art couple benefit cabbage frequent obscure hurry trick segment cool job debate"
rm -rf "$W"; mkdir -p "$W"
PENUMBRA_MAINNET_MODE=${MAINNET:-0} PENUMBRA_ALLOW_DEVNET_KEYS=1 "$R/pd" simplex-start --home "$W/pd" --chain-id "$CHAIN" --grpc-bind $GRPC --pq-rpc-bind 127.0.0.1:26757 --slot-ms 1000 >"$W/pd.log" 2>&1 &
PD=$!; trap 'kill -9 $PD 2>/dev/null' EXIT
for i in $(seq 60); do curl -sf $PQ/status >/dev/null && break; sleep 1; done
curl -sf $PQ/status >/dev/null || { echo "pd did not come up"; tail -30 "$W/pd.log"; exit 1; }
echo "== pd up"; echo "$PHRASE" | "$R/pcli" --home "$W/pcli" init --grpc-url http://$GRPC soft-kms import-phrase >/dev/null
pcli() { "$R/pcli" --home "$W/pcli" "$@"; }
pcli view sync >/dev/null 2>&1 || true
echo "== v1 balance before"; pcli view balance
pcli pq --rpc $PQ init >/dev/null
CMD=$(pcli -o json pq --rpc $PQ migrate --asset upenumbra --amount 1 | python3 -c 'import json,sys;print(json.load(sys.stdin)["run"])')
echo "== $CMD"
# wallet-equivalent: migrate 400 UM worth of upenumbra
TO=$(echo "$CMD" | sed -n 's/.*--to \(penumbra2_[0-9a-f]*\).*/\1/p')
pcli tx withdraw --channel 18446744073709551615 --to "$TO" 400penumbra
echo "== v1 balance after"; pcli view balance
for i in $(seq 30); do
  n=$(curl -sf $PQ/migrate/info | python3 -c 'import json,sys;print(len(json.load(sys.stdin).get("minted",[])))')
  [ "$n" -gt 0 ] && break; sleep 1
done
echo "== /migrate/info minted"; curl -sf $PQ/migrate/info | python3 -c 'import json,sys;print(json.dumps(json.load(sys.stdin).get("minted"),indent=1))'
echo "== pq sync"; pcli pq --rpc $PQ sync
echo "== pq send (spend the migrated note)"
OTHER=$(pcli -o json pq --rpc $PQ address | python3 -c 'import json,sys;print(json.load(sys.stdin)["address"])')
pcli pq --qrom --rpc $PQ send --to "$OTHER" --asset upenumbra --amount 1000000 --fee 10
echo "== pq balance"; pcli pq --rpc $PQ balance
echo "== public PoolMigrateIn refused"; curl -s -o /dev/null -w "%{http_code}\n" -X POST $PQ/migrate/pool -H 'content-type: application/json' -d '{}'
echo "== restart pd on the same home"
kill -9 $PD; wait $PD 2>/dev/null || true
PENUMBRA_MAINNET_MODE=${MAINNET:-0} PENUMBRA_ALLOW_DEVNET_KEYS=1 "$R/pd" simplex-start --home "$W/pd" --chain-id "$CHAIN" --grpc-bind $GRPC --pq-rpc-bind 127.0.0.1:26757 --slot-ms 1000 >"$W/pd2.log" 2>&1 &
PD=$!
for i in $(seq 60); do curl -sf $PQ/status >/dev/null && break; sleep 1; done
echo "== minted after restart"; curl -sf $PQ/migrate/info | python3 -c 'import json,sys;print(len(json.load(sys.stdin).get("minted",[])))'
echo "== second migration after restart"
pcli tx withdraw --channel 18446744073709551615 --to "$TO" 100penumbra
for i in $(seq 30); do
  n=$(curl -sf $PQ/migrate/info | python3 -c 'import json,sys;print(len(json.load(sys.stdin).get("minted",[])))')
  [ "$n" -gt 1 ] && break; sleep 1
done
curl -sf $PQ/migrate/info | python3 -c 'import json,sys;[print(m["seq"],m["amount"],m["position"]) for m in json.load(sys.stdin)["minted"]]'
pcli pq --rpc $PQ sync
pcli pq --qrom --rpc $PQ send --to "$OTHER" --asset upenumbra --amount 50000000 --fee 10
pcli pq --rpc $PQ balance
