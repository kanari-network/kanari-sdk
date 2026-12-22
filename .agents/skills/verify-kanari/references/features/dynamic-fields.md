# Dynamic fields and dynamic object fields

## Sub-features

- `dynamic_field::add / borrow / borrow_mut / remove / exists_ / exists_with_type / field_id`
- `dynamic_object_field` wrapping: a child object materialized as a real object
  owned by the field object
- Field object ids derived from `(parent id, name type, name bytes)`
- DOF child lifecycle: create on add, delete on remove
- Abort codes: already exists, does not exist, type mismatch, invalid child id
- Index invariants: parent-owned index, object index, no orphans

## How to get to it (user POV)

- Store a value under a key inside your object: `dynamic_field::add(&mut obj.id, key, value)`
- Read it back with `borrow`/`borrow_mut`, delete it with `remove`
- Store a whole object under a key: `dynamic_object_field::add` then `remove`
- Re-add a field under the same name with a different value type

## Driving it with verify-kanari

- `cargo test -p kanari-move-runtime-v2 --lib dynamic` - native cache + apply
- `cargo test -p kanari-move-runtime-v2 --test dynamic_field_abort_codes`
- `cargo test -p kanari-move-runtime-v2 --test dynamic_object_field_abort_codes`
- Exhaustive enumeration: `cargo test -p kanari-move-runtime-v2 --lib dynamic_field_exhaustive`
  (basic, name-type, multi-parent, ownership transitions, shared parent, DOF child lifecycle)
- Random sequences: `cargo test -p kanari-move-runtime-v2 --lib dynamic_field_apply_invariants_hold_under_random_sequences`
- Re-add with a new type: `cargo test -p kanari-move-runtime-v2 --lib dynamic_field_readded_with_new_value_type_replaces_object`

Evidence: field object type/version/data, parent-owned index list, object index,
child object presence, supply inventory.

## Gotchas

- Field identity is `(parent, name type, name bytes)` - the **value type is not
  part of the id**. Remove + re-add with a new value type is therefore legal
  and replaces the object; do not "fix" it by rejecting the type change.
- The in-transaction cache keeps one entry per field key: remove followed by
  add collapses to a single `Add` op. For DOF this can orphan the old child
  object (open finding), and a remove→add→remove sequence can resurrect the
  original durable field.
- `exists_with_type` on a cold field can report true for a same-layout but
  different type; use `borrow` when exactness matters.
- Field bytes are `field address || name bytes || value bytes`; a value shorter
  than a UID yields `E_INVALID_CHILD_ID` (3) from `field_id`.
- An immutable parent can neither gain nor lose fields.
- Abort code semantics are Kanari's contract (`0` exists, `1` missing, `2` type
  mismatch); Sui has a separate type-mismatch code. Do not change one without
  the other side (Move module + native + tests).
