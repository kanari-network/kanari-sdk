# Multisig Wallet User Guide

English version — the Thai version is [MULTISIG.md](MULTISIG.md)

A multisig wallet lives in the `0x2::multisig` module (`kanari_system::multisig`):
the wallet object custodies a `Coin<T>` balance itself, and funds can only leave
after a proposal collects enough owner approvals to meet the wallet threshold.
Every command in this guide calls a Move entry function directly via
`kanari client multisig`, and all validation (owner count, threshold, ownership,
expiry, balance) is enforced by the Move contract at execution time — the CLI
only submits calls and never decides validity on its own.

## Lifecycle at a Glance

1. **Create** (`create`) — set the owner list + threshold and fund the wallet.
2. **Propose** (`propose`) — an owner proposes a transfer; the proposer auto-approves.
3. **Approve** (`approve`) — the remaining owners approve until the threshold is met.
4. **Execute** (`execute`) — any owner executes once the threshold is met; the
   proposal is tombstoned as executed and can never run again.
5. **Cancel** (`cancel`) — the proposer cancels a still-live proposal.
6. **Deposit** (`deposit`) — top the wallet up at any time.

## Prerequisites

- A running Kanari node reachable over RPC (or the endpoint configured in your environment)
- The sender's key/wallet for each command (`--from` to pick the account,
  `--password` if the wallet file is encrypted)
- A coin object of the wallet's type owned by the sender (list them with `coins`)
- The address of every wallet owner (hex addresses such as `0x1111...`)

Every command has the form:

```bash
kanari client multisig [--gas-limit <n>] [--gas-price <n>] <command> [options]
```

`--gas-limit` and `--gas-price` are multisig-level flags and go **before** the
subcommand name. When omitted, gas values are taken from the node defaults.

## Amount Formats (`--amount`)

All `--amount` flags accept three forms:

| Form           | Example     | Meaning                                          |
| -------------- | ----------- | ------------------------------------------------ |
| Whole coins    | `1000`      | 1,000 whole coins, scaled by the coin's decimals |
| Decimal        | `1.5`       | 1.5 whole coins                                  |
| Raw base units | `mist:1000` | Exactly 1,000 base units, no decimal scaling     |

Decimals come from the coin's on-chain metadata (protocol settlement coins use
protocol constants: KANARI = 9, USD = 6). If the CLI cannot determine a coin's
decimals it tells you and suggests the `mist:<integer>` form.

## Coin Selection (`--coin`)

Used by `create` and `deposit` to pick the source coin to debit:

- Omit `--coin` — automatically picks your richest coin.
- `--coin auto:<amount>` — picks the smallest owned coin holding at least `<amount>`.
- `--coin <object_id>` — use that exact coin object (see `coins` for IDs).

## Commands

### Create a wallet — `create`

```bash
kanari client multisig create \
  --owners 0x1111...,0x2222...,0x3333... \
  --threshold 2 \
  --amount 100 \
  [--coin <object_id>|auto:<amount>] \
  [--coin-type 0x2::kanari::KANARI] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

- `--owners` (required): comma-separated owner addresses, at least one,
  no duplicates, no zero address.
- `--threshold` (required): minimum approvals, between 1 and the owner count.
- `--amount` (required): initial funding, split off the source coin; the
  remainder stays with the sender.
- `--coin-type`: the wallet's coin type, defaults to `0x2::kanari::KANARI`.

On success the wallet object is transferred to the creator, holding the funding.

### Propose a transfer — `propose`

```bash
kanari client multisig propose \
  --wallet <wallet_object_id> \
  --to <recipient_address> \
  --amount 10 \
  [--description "text"] \
  [--ttl-ms <milliseconds>] \
  [--coin-type <type>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

- The sender must be a wallet owner and counts as the first approval automatically.
- `--ttl-ms`: proposal lifetime in milliseconds; `0` (default) means never expires.
- `--coin-type`: when omitted, the coin type `T` is detected from the wallet object itself.

The proposal is shared as a shared object, so anyone can approve it by proposal ID.

### Approve a proposal — `approve`

```bash
kanari client multisig approve \
  --wallet <wallet_object_id> \
  --proposal <proposal_object_id> \
  [--coin-type <type>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

The sender must be an owner who has not approved this proposal yet.
Once approvals reach the threshold, the proposal can be executed.

### Execute a proposal — `execute`

```bash
kanari client multisig execute \
  --wallet <wallet_object_id> \
  --proposal <proposal_object_id> \
  [--coin-type <type>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

All preconditions are re-validated at execution time (current owner set,
approvals from current owners vs. the current threshold, not expired,
sufficient balance). Funds move from the wallet to the recipient and the
proposal is tombstoned as executed; it cannot be executed twice.

### Cancel a proposal — `cancel`

```bash
kanari client multisig cancel \
  --wallet <wallet_object_id> \
  --proposal <proposal_object_id> \
  [--coin-type <type>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

Only the proposer may cancel, and only before the proposal is executed.

### Deposit — `deposit`

```bash
kanari client multisig deposit \
  --wallet <wallet_object_id> \
  --amount 50 \
  [--coin <object_id>|auto:<amount>] \
  [--coin-type <type>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

Anyone may deposit; ownership is not required. When `--coin-type` is omitted
the coin type is detected from the wallet object itself.

### List your coins — `coins`

```bash
kanari client multisig coins \
  [--from <address>] \
  [--coin-type 0x2::kanari::KANARI] \
  [--rpc <endpoint>]
```

Lists the sender's coin objects of the given type, largest balance first, with
object ID and version — use these IDs for `--coin` / `--wallet`.

## End-to-End Example (2-of-3 Wallet)

Create a 3-owner wallet with threshold 2, funded with 100 KANARI:

```bash
kanari client multisig create \
  --owners 0x1111...,0x2222...,0x3333... \
  --threshold 2 \
  --amount 100
```

Owner 1 proposes paying 10 KANARI to a vendor (counted as approval #1):

```bash
kanari client multisig propose \
  --wallet <wallet_id from create output> \
  --to 0x9999... \
  --amount 10 \
  --description "pay vendor"
```

Owner 2 approves:

```bash
kanari client multisig approve \
  --wallet <wallet_id> \
  --proposal <proposal_id from propose output> \
  --from 0x2222...
```

With the threshold met, any owner can execute:

```bash
kanari client multisig execute \
  --wallet <wallet_id> \
  --proposal <proposal_id> \
  --from 0x3333...
```

## Common Abort Codes (from the Move contract)

| Code | Name                             | Usual cause                                                          |
| ---- | -------------------------------- | -------------------------------------------------------------------- |
| 1    | `E_NOT_OWNER`                    | Sender is not a wallet owner                                         |
| 2    | `E_ALREADY_APPROVED`             | Approving the same proposal twice                                    |
| 3    | `E_THRESHOLD_NOT_MET`            | Not enough approvals yet                                             |
| 4    | `E_TRANSACTION_ALREADY_EXECUTED` | Proposal already executed/cancelled                                  |
| 5    | `E_INVALID_THRESHOLD`            | Threshold outside `1..=owner_count`, or duplicate owners at creation |
| 6    | `E_EMPTY_OWNERS`                 | No owners provided                                                   |
| 10   | `E_INSUFFICIENT_BALANCE`         | Wallet balance cannot cover the proposal amount                      |
| 12   | `E_PROPOSAL_EXPIRED`             | Proposal TTL has elapsed                                             |
| 13   | `E_BINDING_MISMATCH`             | Wallet and proposal do not belong together                           |
| 14   | `E_NOT_PROPOSER`                 | Only the proposer may cancel                                         |
| 17   | `E_ZERO_AMOUNT`                  | Transfer amount is zero                                              |
| 19   | `E_ZERO_ADDRESS`                 | Owner or recipient is the zero address                               |

## Current Limitations

- The CLI has no subcommands for proposing to add/remove an owner or change
  the threshold. The Move module exposes `propose_add_owner` /
  `propose_remove_owner` / `propose_change_threshold` as public functions, but
  they have no entry wrappers, so they cannot be called as entry transactions yet.
- `execute_checked_entry` (deny-list-aware execution for regulated coins) is
  not exposed in the CLI.
- Expired proposals cannot be garbage-collected from the CLI
  (`delete_expired_proposal` in Move needs an entry call). An expired proposal
  simply cannot be approved or executed; wallet funds are unaffected.
