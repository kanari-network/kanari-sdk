# Treasury, governance and kiosk

## Sub-features

- `TreasuryCap<T>` supply: mint, burn, total supply vs object inventory
- USD coin (`0x2::usd::USD`): owned cap (genesis dev wallet), issuer mint, faucet drip
- Governance: proposals, voting, quorum, execution, pause, stake withdrawal
- Kiosk: owner caps, listings, lockout, purchase, personal witness, profits
- Transfer policy: rules, caps, collection withdrawal, owed balance
- KRC-721 / KRC-1155 collections and royalties

## How to get to it (user POV)

- Mint/burn with a `TreasuryCap`, claim USD from the web faucet
- Create and execute a governance proposal
- List an item in a kiosk, buy it, add a rule to a policy

## Driving it with verify-kanari

- Move sources: `crates/kanari-frameworks/packages/kanari-system/sources/`
- Framework build: `cargo test -p kanari-frameworks`
- Runtime flows: `cargo test -p kanari-move-runtime-v2 --lib treasury`,
  `--lib kiosk`, `--lib governance`, `--lib transfer_policy`
- Engine: `cargo test -p kanari-core --lib treasury`, `--lib kiosk`
- Faucet (USD): `cargo test -p kanari-rpc-server --lib faucet`

Evidence: cap total-supply object, minted/burned balances, kiosk listing
state, proposal tally, policy rule set, DAO/fee objects.

## Gotchas

- `usd::init` transfers the USD `TreasuryCap` to the genesis dev wallet
  (retargeted by Rust genesis, like `TreasuryCap<KANARI>`): only the cap
  owner's transactions can mint. The web faucet therefore needs
  `FAUCET_SPONSOR_KEY` to be that wallet's key. USD is a devnet settlement
  coin with no economic backing; treat it as a faucet asset, not collateral.
- `coin::create_currency` / `balance::new_supply` accept any `drop` value as a
  witness (`claim_witness` is a permanent per-type registry). Unlike Sui there
  is no one-time-witness check on these paths, so a first claimant can block
  the legitimate type owner.
- `TransferPolicyCap<T>` is not bound to a policy: a cap for one policy
  authorizes rules/withdrawals on every policy of the same `T`.
- Governance `execute_proposal` ignores the pause flag, and the voting period
  comes from the caller, not from the governance state; quorum math divides
  before multiplying (a `total_supply` below 10_000 yields required = 0).
- Stake withdrawal after the deadline mutates the tally that execution reads.
- Kiosk lockout only guards `delist`; `take` and `reserve`/`unreserve` bypass
  it. `PersonalWitness` carries no kiosk id. `record_profit` is public.
- `math::checked_shl_*` truncates instead of reporting overflow.
