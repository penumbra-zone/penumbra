#!/usr/bin/env bash
# Compute credits (tokenized AI tokens) end to end on one mainnet-mode `pd simplex-start`:
# migrate UM to a provider and a buyer, register provider + SKU, mint, cap check, PayWord
# channel open/pay/settle (over-claim rejected), close, refund, provider exit.
#   cargo build --release -p pd -p pcli && deployments/scripts/compute-market-e2e.sh
set -euo pipefail
R=${R:-$(cd "$(dirname "$0")/../.." && pwd)/target/release}; W=${W:-$(mktemp -d)/compute-market-e2e}
pkill -9 -f "^$R/pd simplex-start" || true; sleep 1; rm -rf $W; mkdir -p $W
(PENUMBRA_MAINNET_MODE=1 setsid $R/pd simplex-start --home $W/pd --chain-id penumbra-local-pq --grpc-bind 127.0.0.1:18080 --pq-rpc-bind 127.0.0.1:26757 --slot-ms 1000 >$W/pd.log 2>&1 &)
for i in $(seq 60); do curl -sf localhost:26757/status >/dev/null && break; sleep 1; done
PQ=http://127.0.0.1:26757
echo "comfort ten front cycle churn burger oak absent rice ice urge result art couple benefit cabbage frequent obscure hurry trick segment cool job debate" | $R/pcli --home $W/v1 init --grpc-url http://127.0.0.1:18080 soft-kms import-phrase >/dev/null
$R/pcli --home $W/v1 view sync >/dev/null 2>&1 || true
$R/pcli --home $W/v1 view balance | grep -E " penumbra$|[0-9]penumbra " | head -3
for who in prov buyer; do mkdir -p $W/$who; $R/pcli --home $W/$who pq --rpc $PQ init >/dev/null; done
addr() { $R/pcli --home $W/$1 -o json pq --rpc $PQ address | python3 -c 'import json,sys;print(json.load(sys.stdin)["address"])'; }
for i in 0 1; do
  $R/pcli --home $W/val$i init --grpc-url http://127.0.0.1:18080 soft-kms import-phrase < $W/pd/v1-validators/validator-$i.seed >/dev/null
  $R/pcli --home $W/val$i view sync >/dev/null 2>&1 || true
  $R/pcli --home $W/val$i tx withdraw --channel 18446744073709551615 --to $(addr prov) 600penumbra >/dev/null
done
$R/pcli --home $W/v1 tx withdraw --channel 18446744073709551615 --to $(addr buyer) 50penumbra >/dev/null
sleep 4
for who in prov buyer; do $R/pcli --home $W/$who pq --rpc $PQ sync | tail -1; done
P="$R/pcli --home $W/prov pq --qrom --rpc $PQ compute"
B="$R/pcli --home $W/buyer pq --qrom --rpc $PQ compute"
$P register-provider --bond 1000000000
SKU=$($P add-sku --model llama-3.1-70b-instruct --tokens-per-credit 1000 --price 2000 --capacity 5000 | tee /dev/stderr | awk '{print $2}')
$B mint --sku $SKU --credits 3000
echo "== mint past cap (4*5000=20000) must fail:"; $B mint --sku $SKU --credits 17001 2>&1 | tail -1 || true
CH=$($B open --sku $SKU --credits 2000 --blocks 600 | tee /dev/stderr | awk '{print $2}')
TOKEN=$($B pay --channel $CH --units 750)
echo "== settle with too many units must fail:"; $P settle --channel $CH --units 751 --token $TOKEN 2>&1 | tail -1 || true
$P settle --channel $CH --units 750 --token $TOKEN
$B close --channel $CH
$B refund --sku $SKU --credits 2250
$R/pcli --home $W/buyer pq --rpc $PQ balance
$R/pcli --home $W/prov pq --rpc $PQ balance
curl -s $PQ/compute/market | python3 -c 'import json,sys;m=json.load(sys.stdin);print("skus:",[(s["outstanding"],s["backing_um"]) for s in m["skus"]],"channels:",len(m["channels"]))'
$P exit
