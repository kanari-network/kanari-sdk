# Governance User Guide

On-chain governance lives in `0x3::governance` (`kanari_governance::governance`):
a shared `GovernanceState` object coordinates staked voting over shared
`Proposal` objects. Creating a proposal escrows a deposit coin, voting stakes
real `Coin<KANARI>` objects whose value becomes the voter's weight, and after
the voting window closes anyone can record the outcome. Stakes and the deposit
are refundable afterwards, so participation costs time, not principal.

Every command in this guide calls a Move entry function directly via
`kanari client governance`. Validation (deposit size, title limits, voting
window, one-side-per-voter, quorum, pause state) is enforced by the Move
contract; the CLI only submits calls and resolves object inputs from chain state.

## How It Works

1. **Create proposal** — the creator escrows a whole coin object as the deposit
   (at least `10_000` base units). The proposal is shared, so any holder can vote.
2. **Vote** — casting a vote stakes a whole coin object. The coin's full value
   is the weight. A voter may top up the same side with more coins, but
   switching sides aborts.
3. **Execute** — once the voting window closes, anyone can execute. The outcome
   is recorded: it _passes_ only if `yes_votes > no_votes` **and** quorum is met
   (`total_staked >= (total_supply / 10000) * quorum_threshold`, integer
   division first).
4. **Withdraw** — after the window closes, voters reclaim their stakes; after
   execution, the creator reclaims the deposit.

Two things to know up front:

- **Execution is signaling only.** `execute_proposal` records pass/fail in the
  proposal object; there is no executable payload and nothing is enacted
  automatically on other contracts.
- **Quorum needs a synced supply.** `GovernanceState.total_supply` starts at 0,
  which makes the required quorum 0 (trivially met) until an admin syncs it
  with `set-total-supply`. Treat that sync as part of deployment.

## Prerequisites

- A running Kanari node reachable over RPC (or the endpoint configured in your environment)
- The sender's key/wallet for each command (`--from` to pick the account,
  `--password` if the wallet file is encrypted)
- `Coin<KANARI>` objects owned by the sender for proposal deposits and vote stakes
  (find them with `kanari client multisig coins` or `kanari client objects`)
- The shared `GovernanceState` object ID (created once at package init; ask your
  node operator or query shared objects of type `0x3::governance::GovernanceState`)
- For admin commands: the `GovernanceCap` object ID, owned by the admin account

Every command has the form:

```bash
kanari client governance [--gas-limit <n>] [--gas-price <n>] <command> [options]
```

`--gas-limit` and `--gas-price` are governance-level flags and go **before**
the subcommand name. When omitted, gas values are taken from the node defaults.

Common options on every subcommand: `--from <address>`, `--password <pass>`,
and `--rpc <endpoint>`.

## Units and Limits

- **Voting period is in milliseconds.** `--voting-period` defaults to
  `604800000` (7 days). The window is `created_at + voting_period` compared
  against the chain clock (`epoch_timestamp_ms`).
- **Deposit coin is escrowed whole.** There is no deposit-amount flag: the
  entire `--coin` object becomes the escrowed deposit, and its value must be
  at least `10_000` base units (`mist`, i.e. 10,000 raw units before decimal
  scaling). Pick or split a coin accordingly.
- **Vote stakes are whole coins.** Each `cast-vote` escrows the full value of
  the `--coin` object. Split coins first if you want a partial stake.
- **Title** must be 1–256 bytes; **description** at most 4096 bytes.
- **Quorum** is in basis points of `total_supply` (10000 = 100%, default 1000 = 10%).

## Commands

### Create a proposal — `create-proposal`

```bash
kanari client governance create-proposal \
  --state <governance_state_id> \
  --coin <deposit_coin_id> \
  --title "Proposal title" \
  [--description "Details"] \
  [--voting-period <milliseconds>] \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

- `--state` (required): shared `GovernanceState` object ID.
- `--coin` (required): your coin object to escrow as the deposit (value ≥ 10,000 base units).
- `--title` (required), `--description` (default empty), `--voting-period` (default `604800000` ms).

Permissionless — no capability needed. The new proposal is a shared object;
note its ID from the transaction output for the steps below.

### Cast a vote — `cast-vote`

```bash
kanari client governance cast-vote \
  --state <governance_state_id> \
  --proposal <proposal_id> \
  --support <true|false> \
  --coin <stake_coin_id> \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

The whole `--coin` object is staked behind yes (`true`) or no (`false`).
Voting again with the same side tops up your stake; voting the opposite side
aborts. Amount must be > 0 and the window must still be open.

### Execute a proposal — `execute-proposal`

```bash
kanari client governance execute-proposal \
  --state <governance_state_id> \
  --proposal <proposal_id> \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

Callable by anyone once the voting window has closed. Records `executed = true`
and the pass/fail result (yes-majority and quorum). Executing twice aborts.

### Withdraw your stake — `withdraw-stake`

```bash
kanari client governance withdraw-stake \
  --proposal <proposal_id> \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

After the voting window closes (execution is not required first), each voter
reclaims exactly what they staked. Voting tallies decrease accordingly.

### Withdraw the creator deposit — `withdraw-deposit`

```bash
kanari client governance withdraw-deposit \
  --proposal <proposal_id> \
  [--from <address>] [--password <pass>] [--rpc <endpoint>]
```

Creator only, and only after the proposal has been executed.
The full deposit coin is returned to the creator.

### Admin: pause / unpause — `pause`, `unpause`

```bash
kanari client governance pause   --cap <governance_cap_id> --state <governance_state_id>
kanari client governance unpause --cap <governance_cap_id> --state <governance_state_id>
```

Requires the `GovernanceCap` (must be owned by the sender). While paused,
creating proposals and casting votes abort; executing and withdrawing still work.

### Admin: set voting period — `set-voting-period`

```bash
kanari client governance set-voting-period \
  --cap <governance_cap_id> --state <governance_state_id> \
  --period-ms <milliseconds>
```

Updates the stored default voting period in `GovernanceState`. Note that each
proposal carries its own period from creation time (`--voting-period` on
`create-proposal`), so this does not retroactively change open proposals.

### Admin: set quorum threshold — `set-quorum-threshold`

```bash
kanari client governance set-quorum-threshold \
  --cap <governance_cap_id> --state <governance_state_id> \
  --threshold-bps <0..10000>
```

Sets the quorum in basis points of `total_supply` (default 1000 = 10%).

### Admin: sync total supply — `set-total-supply`

```bash
kanari client governance set-total-supply \
  --cap <governance_cap_id> --state <governance_state_id> \
  --treasury-cap <treasury_cap_object_id>
```

Reads the authoritative KANARI total supply directly from the treasury cap
object and stores it as `total_supply` for quorum math. Run this after
deployment and whenever supply changes materially; until then the required
quorum is 0.

## End-to-End Example

Create a proposal by escrowing a deposit coin (7-day default window):

```bash
kanari client governance create-proposal \
  --state <state_id> \
  --coin <deposit_coin_id> \
  --title "Fund the new grants program" \
  --description "Allocate treasury support for ecosystem grants."
```

Vote yes by staking a coin (repeat with `--support false` to vote no;
top up by casting again on the same side):

```bash
kanari client governance cast-vote \
  --state <state_id> \
  --proposal <proposal_id> \
  --support true \
  --coin <stake_coin_id>
```

After the window closes, anyone records the outcome, voters withdraw their
stakes, and the creator reclaims the deposit:

```bash
kanari client governance execute-proposal --state <state_id> --proposal <proposal_id>

kanari client governance withdraw-stake --proposal <proposal_id>   # each voter

kanari client governance withdraw-deposit --proposal <proposal_id> # creator only
```

## Common Abort Codes (from the Move contract)

| Code | Name                          | Usual cause                                    |
| ---- | ----------------------------- | ---------------------------------------------- |
| 0    | `E_GOVERNANCE_PAUSED`         | Governance is paused by admin                  |
| 1    | `E_EMPTY_TITLE`               | Title is empty                                 |
| 2    | `E_TITLE_TOO_LONG`            | Title exceeds 256 bytes                        |
| 3    | `E_DESCRIPTION_TOO_LONG`      | Description exceeds 4096 bytes                 |
| 4    | `E_INVALID_VOTING_PERIOD`     | Voting period is 0                             |
| 5    | `E_PROPOSAL_ALREADY_EXECUTED` | Proposal already executed                      |
| 6    | `E_VOTING_ENDED`              | Voting window is closed                        |
| 7    | `E_VOTING_NOT_ENDED`          | Window still open (execute/withdraw too early) |
| 9    | `E_ZERO_AMOUNT`               | Stake coin value is 0                          |
| 10   | `E_INVALID_THRESHOLD`         | Quorum threshold above 10000 bps               |
| 11   | `E_ALREADY_VOTED`             | Trying to switch sides after voting            |
| 12   | `E_NO_STAKE`                  | Nothing to withdraw for this sender            |
| 13   | `E_NOT_CREATOR`               | Only the creator may withdraw the deposit      |
| 14   | `E_DEPOSIT_TOO_LOW`           | Deposit coin below 10,000 base units           |
| 15   | `E_DEPOSIT_RETURNED`          | Deposit already reclaimed                      |
| 16   | `E_PROPOSAL_NOT_EXECUTED`     | Deposit withdrawal before execution            |

## Current Limitations

- **Signaling only:** execution records pass/fail; it does not enact payloads
  or call other contracts. Acting on the result is an off-chain/social step
  (or a separate transaction by whoever governs the target system).
- **Per-proposal period:** the voting period is fixed at creation from
  `--voting-period`; the admin `set-voting-period` only updates the stored
  default value in `GovernanceState` and affects nothing retroactively.
- **Quorum before supply sync:** with `total_supply = 0` the required quorum
  is 0, so pass/fail is decided by yes/no majority alone until an admin runs
  `set-total-supply`.
- **No read subcommands:** tallies and state (`vote_tally`, `stake_of`, `is_executed`,
  `execution_result`, `deposit_of`, `get_proposal_count`, `get_voting_period`,
  `get_quorum_threshold`, `get_total_supply`, `is_paused`) are Move view
  functions; read them through the generic view/object query commands rather
  than dedicated governance subcommands.
- **Whole coins only:** deposits and stakes escrow entire coin objects. Split
  coins beforehand (e.g. with the pay/transfer flows) when you need a partial stake.
