# Object model

## Sub-features

- Owner kinds: `AddressOwner`, `ObjectOwner`, `Shared { initial_shared_version }`, `Immutable`
- Closed ownership: object-owned children are only reachable through their parent
- UID/ID records, canonical object ids, versions and digests
- Object linearity: a consumed object cannot be reused in the same transaction
- Wrapping: an object consumed by value into another object leaves the top-level set
- Transfers: `transfer`, `freeze` (immutable), `share` (shared)

## How to get to it (user POV)

- Hold an object as an address owner and transfer it
- Put a `Coin` inside your own `Wrapper { inner: Coin }` and transfer the wrapper
- Freeze an object so nobody can mutate it, or share it so anyone can use it as a mutable input
- Try to pass an object-owned child directly as a transaction input (must be refused)

## Driving it with verify-kanari

- `cargo test -p kanari-move-runtime-v2 --lib object` - ownership, transfers, lifecycle
- `cargo test -p kanari-move-runtime-v2 --lib object_ownership_cascade`
- `cargo test -p kanari-core --lib wrapping_an_object_removes_it_from_top_level_state`
- `cargo test -p kanari-core --lib programmable_rejects_reusing_consumed_movecall_object`
- `cargo test -p kanari-move-runtime-v2 --lib sui_object_model_conformance`
- State-level ownership transitions: `tests/unit/apply_tests.rs`
  (`dynamic_field_ownership_transition_exhaustive_sequences`)

Evidence to collect: the stored object's owner kind/version, the object and
owner index lists, and `validate_no_lost_tokens()` after wrapping.

## Gotchas

- Wrapping has no `Wrapped`/`Unwrapped` effect kind: a wrapped object is
  reported as `Deleted`. Adding new kinds is an RPC/indexer schema change.
- A consumed-by-value object that was not re-created is marked deleted at
  execution time; if it never existed in state, do not expect a tombstone path.
- Shared objects are only valid by reference in entry calls. Binding one by
  value is rejected.
- An immutable object cannot be a mutable input, and dynamic fields cannot be
  added to or removed from an immutable parent.
- Objects owned by `0x0`/system addresses are readable by anyone, but a
  mutable borrow still requires the sender to be the owner.
- `owner_kind.initial_shared_version` is pinned, but the shared object ref
  version is the *initial* one while the digest commits to the *current*
  state: check both.
