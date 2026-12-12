#!/usr/bin/env bash
# Gateway end to end on one mainnet-mode `pd simplex-start`: a provider serves a hub model through
# `pd compute-provider` (in front of an OpenAI-compatible upstream, here a mock unless UPSTREAM is
# set), a buyer uses `pcli pq compute gateway` as a plain OpenAI endpoint. Covers: auto mint +
# channel open, pay-after metering, cap on the last credit, exhaustion -> new channel, refusing
# unpaid requests, settle from the proxy's tokens, buyer close.
#   cargo build --release -p pd -p pcli && deployments/scripts/compute-gateway-e2e.sh
#   UPSTREAM=http://127.0.0.1:11434/v1 UPSTREAM_MODEL=qwen2.5:0.5b deployments/scripts/compute-gateway-e2e.sh
set -euo pipefail
D=$(cd "$(dirname "$0")" && pwd); R=${R:-$D/../../target/release}; W=${W:-$(mktemp -d)/compute-gateway-e2e}
kill_all() { pkill -9 -f "pd simplex-start.*127.0.0.1:26757" || true; pkill -9 -f "pd compute-provider.*127.0.0.1:26910" || true; pkill -9 -f "pcli.*compute gateway" || true; pkill -9 -f "mock-openai-upstream.py" || true; }
kill_all; sleep 1; rm -rf $W; mkdir -p $W; trap kill_all EXIT
(PENUMBRA_MAINNET_MODE=1 setsid $R/pd simplex-start --home $W/pd --chain-id penumbra-local-pq --grpc-bind 127.0.0.1:18080 --pq-rpc-bind 127.0.0.1:26757 --slot-ms 1000 >$W/pd.log 2>&1 &)
for i in $(seq 60); do curl -sf localhost:26757/status >/dev/null && break; sleep 1; done
PQ=http://127.0.0.1:26757
for who in prov buyer; do mkdir -p $W/$who; $R/pcli --home $W/$who pq --rpc $PQ init >/dev/null; done
addr() { $R/pcli --home $W/$1 -o json pq --rpc $PQ address | python3 -c 'import json,sys;print(json.load(sys.stdin)["address"])'; }
for i in 0 1; do
  $R/pcli --home $W/val$i init --grpc-url http://127.0.0.1:18080 soft-kms import-phrase < $W/pd/v1-validators/validator-$i.seed >/dev/null
  $R/pcli --home $W/val$i view sync >/dev/null 2>&1 || true
  $R/pcli --home $W/val$i tx withdraw --channel 18446744073709551615 --to $(addr prov) 610penumbra >/dev/null
done
echo "comfort ten front cycle churn burger oak absent rice ice urge result art couple benefit cabbage frequent obscure hurry trick segment cool job debate" | $R/pcli --home $W/v1 init --grpc-url http://127.0.0.1:18080 soft-kms import-phrase >/dev/null
$R/pcli --home $W/v1 view sync >/dev/null 2>&1 || true
$R/pcli --home $W/v1 tx withdraw --channel 18446744073709551615 --to $(addr buyer) 50penumbra >/dev/null
sleep 4; for who in prov buyer; do $R/pcli --home $W/$who pq --rpc $PQ sync | tail -1; done
P="$R/pcli --home $W/prov pq --qrom --rpc $PQ compute"

mkdir -p $W/model; echo '{"model":"stand-in"}' > $W/model/config.json
$P register-provider --bond 1000000000
MODEL=$($P publish-model --dir $W/model --name test-chat-model --license apache-2.0 | awk '/published/{print $2}')
$P add-sku --model $MODEL --tokens-per-credit 100 --price 2000 --capacity 1000
$P set-endpoint --url http://127.0.0.1:26910
PID=$(python3 -c 'import json;print(json.load(open("'$W/prov/pq-compute.json'"))["provider_id"])')
if [ -z "${UPSTREAM:-}" ]; then (setsid python3 $D/mock-openai-upstream.py 26920 >/dev/null 2>&1 &); UPSTREAM=http://127.0.0.1:26920/v1; UPSTREAM_MODEL=mock; fi
(setsid $R/pd compute-provider --bind 127.0.0.1:26910 --upstream $UPSTREAM --pq-rpc $PQ --provider-id $PID --serve $MODEL=$UPSTREAM_MODEL --state $W/prov/provider-state.json >$W/provider.log 2>&1 &)
(setsid $R/pcli --home $W/buyer pq --qrom --rpc $PQ compute gateway --bind 127.0.0.1:8787 --channel-credits 5 --channel-blocks 600 >$W/gateway.log 2>&1 &)
sleep 2
ask() { curl -s http://127.0.0.1:8787/v1/chat/completions -H 'content-type: application/json' -d '{"model":"test-chat-model","messages":[{"role":"user","content":"hi"}],"max_tokens":400}' | python3 -c 'import json,sys;r=json.load(sys.stdin);print(r.get("choices",[{}])[0].get("message",{}).get("content"),"|",r.get("penumbra_compute",r.get("error")))'; }
echo "== /v1/models"; curl -s http://127.0.0.1:8787/v1/models
echo; for i in 1 2 3 4; do echo "== request $i"; ask; done
CH1=$(python3 -c 'import json;b=json.load(open("'$W/buyer/pq-compute.json'"));print([k for k,v in b["channels"].items() if v["done"]][0])')
echo "== unpaid request straight to the provider must be refused:"
curl -s -o /dev/null -w "%{http_code}\n" http://127.0.0.1:26910/v1/chat/completions -H "x-compute-channel: $CH1" -H 'x-compute-paid-units: 0' -H 'content-type: application/json' -d '{"messages":[]}'
echo "== provider settles from the proxy's tokens"; $P settle-proxy --proxy http://127.0.0.1:26910
$R/pcli --home $W/buyer pq --qrom --rpc $PQ compute close --channel $CH1
curl -s $PQ/compute/market | python3 -c 'import json,sys;m=json.load(sys.stdin);print("skus:",[(s["outstanding"],s["backing_um"]) for s in m["skus"]],"open channels:",len(m["channels"]))'
$R/pcli --home $W/prov pq --rpc $PQ balance | grep upenumbra
