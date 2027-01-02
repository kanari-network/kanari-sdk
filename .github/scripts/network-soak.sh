#!/usr/bin/env bash
# 4-authority network soak: boot a fresh devnet cluster, verify height
# convergence over RPC, kill + restart one authority, and verify the
# cluster (including the restarted node) converges again.
set -euo pipefail

ROOT="$(cd "$(dirname "$0")/../.." && pwd)"
BIN="$ROOT/target/debug/kanari-node"
WORK="$(mktemp -d)"
PIDS=()

cleanup() {
    for pid in "${PIDS[@]:-}"; do
        kill "$pid" 2>/dev/null || true
    done
    rm -rf "$WORK"
}
trap cleanup EXIT

echo "== building kanari-node =="
cargo build --manifest-path "$ROOT/Cargo.toml" -p kanari-node

echo "== generating consensus keys =="
"$BIN" consensus-keygen --node-count 4 --output-dir "$WORK/keys" --force

AUTH_FILE="$WORK/authorities.txt"
printf '0x1\n0x2\n0x3\n0x4\n' > "$AUTH_FILE"

echo "== resolving peer ids =="
declare -a PEER_IDS=()
for i in 1 2 3 4; do
    peer_id="$("$BIN" p2p-peer-id --network devnet --data-dir "$WORK/node$i")"
    PEER_IDS+=("$peer_id")
done
PEER_MAP=""
for i in 1 2 3 4; do
    PEER_MAP+="${PEER_IDS[$((i - 1))]}=0x$i,"
done
PEER_MAP="${PEER_MAP%,}"

start_node() {
    local i="$1"
    local p2p_port=$((19000 + (i - 1) * 10))
    local rpc_port=$((19001 + (i - 1) * 10))
    local bootstrap=()
    if [ "$i" -gt 1 ]; then
        bootstrap=(--bootstrap "/ip4/127.0.0.1/tcp/19000")
    fi
    "$ROOT/target/debug/kanari-node" start \
        --network devnet \
        --p2p-port "$p2p_port" \
        --rpc-port "$rpc_port" \
        --rpc-host 127.0.0.1 \
        --data-dir "$WORK/node$i" \
        --authority-id "0x$i" \
        --authorities 0x1,0x2,0x3,0x4 \
        --genesis "$ROOT/crates/kanari-genesis/devnet-genesis.json" \
        --consensus-private-key-file "$WORK/keys/node$i-consensus-private-key.key" \
        --consensus-public-keys "$WORK/keys/consensus-public-keys.bcs" \
        --peer-authority "$PEER_MAP" \
        "${bootstrap[@]}" >"$WORK/node$i.log" 2>&1 &
    PIDS+=($!)
    echo "started node $i pid=$! rpc=$rpc_port"
}

height_of() {
    local rpc_port="$1"
    curl -s --max-time 5 -X POST "http://127.0.0.1:$rpc_port" \
        -H 'content-type: application/json' \
        -d '{"jsonrpc":"2.0","method":"kanari_getStats","params":[],"id":1}' \
    | python3 -c '
import json, sys
def find(o, key):
    if isinstance(o, dict):
        if key in o and isinstance(o[key], int):
            return o[key]
        for v in o.values():
            r = find(v, key)
            if r is not None:
                return r
    if isinstance(o, list):
        for v in o:
            r = find(v, key)
            if r is not None:
                return r
    return None
print(find(json.load(sys.stdin), "height") or "")
'
}

wait_converged() {
    local label="$1"
    local deadline=$((SECONDS + 180))
    while [ "$SECONDS" -lt "$deadline" ]; do
        local heights=()
        for i in 1 2 3 4; do
            local rpc_port=$((19001 + (i - 1) * 10))
            heights+=("$(height_of "$rpc_port")")
        done
        if [ -n "${heights[0]}" ] \
            && [ "${heights[0]}" = "${heights[1]}" ] \
            && [ "${heights[1]}" = "${heights[2]}" ] \
            && [ "${heights[2]}" = "${heights[3]}" ]; then
            echo "$label: converged at height ${heights[0]}"
            return 0
        fi
        sleep 3
    done
    echo "$label: heights did not converge: ${heights[*]}" >&2
    for i in 1 2 3 4; do
        echo "--- node$i log (tail) ---" >&2
        tail -20 "$WORK/node$i.log" >&2 || true
    done
    return 1
}

echo "== booting 4-authority cluster =="
for i in 1 2 3 4; do
    start_node "$i"
done
wait_converged "initial boot"

echo "== restarting node 2 =="
kill "${PIDS[1]}"
PIDS[1]=""
sleep 2
start_node 2
wait_converged "after restart"

echo "network soak OK"
