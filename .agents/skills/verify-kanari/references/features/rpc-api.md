# RPC API

## Sub-features

- JSON-RPC over HTTP (`/` and `/rpc`), POST-only
- Bearer-token auth (`KANARI_RPC_AUTH_TOKEN`), CORS configuration
- Request body limit, concurrency limit, timeout, per-IP rate limit
- Object queries: `getObject`, `getObjects`, `getOwnedObjects`,
  `getObjectsByType`, `getObjectByRef`
- Transaction queries: submit, list, count, cursor walk, fungible transfers
- Balance/supply: `listTokens`, `getFungibleAsset`, holders, owner balances
- KRC-721/1155, NFT, multisig, module, governance endpoints
- Metrics (`/metrics`), zkLogin pk/salt routes
- USD faucet

## How to get to it (user POV)

- Start a node and call `http://<host>:19001` with a JSON-RPC POST
- Browser access is not a valid check: GET returns 405 (or 401 with auth)

## Driving it with verify-kanari

```powershell
# health (token required when KANARI_RPC_AUTH_TOKEN is set)
curl.exe -s -X POST http://127.0.0.1:19001 -H "Content-Type: application/json" -H "Authorization: Bearer $env:KANARI_RPC_AUTH_TOKEN" -d '{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"kanari_health\",\"params\":[]}'
```

- `cargo test -p kanari-rpc-server --lib` (113 tests)
- Auth: `cargo test -p kanari-rpc-server --lib bearer_token_gates`
- `cargo test -p kanari-e2e-tests --test chain_rpc`
- Paging: `cargo test -p kanari-move-runtime-v2 --lib query_objects_paged`

Evidence: HTTP status, JSON body, object pages with `next_cursor`, metrics text.

## Gotchas

- Tests must not inherit the operator's `KANARI_RPC_AUTH_TOKEN`; use
  `create_router_with_auth_token(state, None)`.
- When a token is configured, every route needs it, including `/metrics`.
- CORS is closed by default; set `KANARI_RPC_CORS_ORIGIN` explicitly.
- `getObjects {}` used to materialize the entire object set: pages are capped
  at 100 by default (max 1000), with `next_cursor`.
- `kanari_countTransactions` walks full history while holding the blockchain
  read lock; `listTokens` snapshots state now, but supply scans are still
  expensive.
- `/zklogin/pk` is cached; `/zklogin/salt` runs on the blocking pool.
- Faucet cooldown is enforced under the claim lock; the IP bucket still uses
  the TCP peer address.
