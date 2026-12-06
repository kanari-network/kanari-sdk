module

public import Init

@[expose] public section

namespace KanariMoveRuntime

namespace Runtime

/-!
Model of `MoveRuntime::load_object_by_ref_checked`.

Rust source: `move-execution/v2/kanari-move-runtime-v2/src/move_runtime/mod.rs`
(lines 391-433). The relevant behaviour is:

```text
load_object_by_ref_checked(object_ref):
  stored = object_storage.get_object(object_ref.object_id)?   -- 392-395
  if stored.owner_kind = Shared { initial_shared_version }:    -- 397
      require object_ref.version = initial_shared_version      -- 398-404
      require object_ref.digest  = digest(stored)              -- 405-413
      return Ok stored                                         -- 414
  require stored.version = object_ref.version                 -- 417-423
  require object_ref.digest = digest(stored)                  -- 424-431
  return Ok stored                                             -- 432
```

Two things are modelled more faithfully than a bare predicate:

1. **The digest is not an independent field.** In Rust
   `StoredObject::digest` (`src/storage/object_storage.rs:78-80`) is
   `object_digest_v1(id, version, owner_kind, type_name, data)`
   (`crates/kanari-types/src/transaction/objects.rs:148-183`), so it commits
   to the object version. Here the digest is produced by an opaque hash
   `hashFn : DigestInput → String`; a *version-injective* hash lets us prove
   that a reference minted from an older object state cannot satisfy the
   digest check for a newer state.

2. **The lookup (not-found) path is modelled.** `loadObjectByRefChecked`
   returns a `LoadResult`, including `notFound`, `versionMismatch` and
   `digestMismatch`, mirroring the `with_context` / `ensure!` control flow.

This is still a model, not a refinement proof about Rust execution. The
`hashFn` is uninterpreted, so the digest theorems are conditional on
`VersionInjective hashFn` (an abstraction of blake3 collision resistance /
preimage behaviour on the version component).
-/

/-- Rust `ObjectOwnerKind` (`crates/kanari-types/src/transaction/objects.rs:9-21`). -/
inductive OwnerKind where
  | addressOwner
  | shared (initialSharedVersion : Nat)
  | immutable
  | objectOwner
  deriving Repr, DecidableEq

/-- Rust `ObjectRef` (`crates/kanari-types/src/transaction/objects.rs:190-195`). -/
structure ObjectRef where
  objectId : String
  version : Nat
  digest : String
  deriving Repr, DecidableEq

/-- Rust `StoredObject` minus the derived digest field
(`src/storage/object_storage.rs:62-70`). -/
structure StoredObject where
  id : String
  version : Nat
  ownerKind : OwnerKind
  typeName : String
  data : List UInt8
  deriving Repr, DecidableEq

/-- The exact input to `object_digest_v1`
(`crates/kanari-types/src/transaction/objects.rs:148-183`). -/
structure DigestInput where
  objectId : String
  version : Nat
  ownerKind : OwnerKind
  typeName : String
  data : List UInt8
  deriving Repr, DecidableEq

/-- Project a stored object onto the digest preimage. -/
def digestInput (o : StoredObject) : DigestInput :=
  { objectId := o.id
    version := o.version
    ownerKind := o.ownerKind
    typeName := o.typeName
    data := o.data }

/-- `StoredObject::digest` with an uninterpreted hash. -/
def storedDigest (hashFn : DigestInput → String) (o : StoredObject) : String :=
  hashFn (digestInput o)

/-- The version that the object-ref check compares `object_ref.version` against:
`initial_shared_version` for shared objects, `stored.version` otherwise
(Rust lines 397-404 and 417-423 collapse to this single selector). -/
def checkedVersion (o : StoredObject) : Nat :=
  match o.ownerKind with
  | .shared initial => initial
  | _ => o.version

/-- Outcome of the checked load (Rust `Result<StoredObject>`). -/
inductive LoadError where
  | notFound
  | versionMismatch
  | digestMismatch
  deriving Repr, DecidableEq

inductive LoadResult where
  | ok (stored : StoredObject)
  | err (error : LoadError)
  deriving Repr, DecidableEq

/-- Model of `load_object_by_ref_checked` (Rust lines 391-433). -/
def loadObjectByRefChecked
    (hashFn : DigestInput → String)
    (lookup : String → Option StoredObject)
    (ref : ObjectRef) : LoadResult :=
  match lookup ref.objectId with
  | none => .err .notFound
  | some stored =>
      if ref.version = checkedVersion stored then
        if ref.digest = storedDigest hashFn stored then
          .ok stored
        else
          .err .digestMismatch
      else
        .err .versionMismatch

/-- Acceptance predicate: the found object satisfies both `ensure!` checks.
This is exactly "the load returns `.ok`" (see `load_ok_iff_valid`). -/
def ObjectRefValid (hashFn : DigestInput → String) (ref : ObjectRef) (stored : StoredObject) : Prop :=
  ref.version = checkedVersion stored ∧ ref.digest = storedDigest hashFn stored

/-- Pre-fix predicate: every object ref was checked against the *current stored
version*, which produced `expected 1, found 3` for a shared object whose
`initial_shared_version` was 1 but whose stored version had advanced to 3. -/
def BuggyObjectRefValid (hashFn : DigestInput → String) (ref : ObjectRef) (stored : StoredObject) : Prop :=
  ref.version = stored.version ∧ ref.digest = storedDigest hashFn stored

/-- A hash is version-injective: equal digests force equal committed versions.
This abstracts the commitment property of `object_digest_v1` that the stale
digest argument relies on. -/
def VersionInjective (hashFn : DigestInput → String) : Prop :=
  ∀ a b, hashFn a = hashFn b → a.version = b.version

/-! ## Characterising the checked load -/

/-- `loadObjectByRefChecked` returns `.ok stored` exactly when the stored object
is found and satisfies `ObjectRefValid`. -/
theorem load_ok_iff_valid
    (hashFn : DigestInput → String) (lookup : String → Option StoredObject)
    (ref : ObjectRef) (stored : StoredObject)
    (hlookup : lookup ref.objectId = some stored) :
    loadObjectByRefChecked hashFn lookup ref = .ok stored ↔
      ObjectRefValid hashFn ref stored := by
  unfold loadObjectByRefChecked
  rw [hlookup]
  unfold ObjectRefValid
  by_cases hv : ref.version = checkedVersion stored
  · by_cases hd : ref.digest = storedDigest hashFn stored
    · simp [hv, hd]
    · simp [hv, hd]
  · simp [hv]

/-- Missing object ids are rejected (`get_object` returns `None`, Rust 392-395). -/
theorem load_missing_object
    (hashFn : DigestInput → String) (lookup : String → Option StoredObject)
    (ref : ObjectRef) (hmiss : lookup ref.objectId = none) :
    loadObjectByRefChecked hashFn lookup ref = .err .notFound := by
  unfold loadObjectByRefChecked
  rw [hmiss]

/-- A version disagreement is rejected (Rust 398-404 / 417-423). -/
theorem load_version_mismatch
    (hashFn : DigestInput → String) (lookup : String → Option StoredObject)
    (ref : ObjectRef) (stored : StoredObject)
    (hlookup : lookup ref.objectId = some stored)
    (hver : ref.version ≠ checkedVersion stored) :
    loadObjectByRefChecked hashFn lookup ref = .err .versionMismatch := by
  unfold loadObjectByRefChecked
  rw [hlookup]
  simp [hver]

/-- A digest disagreement is rejected even when the version matches
(Rust 405-413 / 424-431). -/
theorem load_digest_mismatch
    (hashFn : DigestInput → String) (lookup : String → Option StoredObject)
    (ref : ObjectRef) (stored : StoredObject)
    (hlookup : lookup ref.objectId = some stored)
    (hver : ref.version = checkedVersion stored)
    (hdig : ref.digest ≠ storedDigest hashFn stored) :
    loadObjectByRefChecked hashFn lookup ref = .err .digestMismatch := by
  unfold loadObjectByRefChecked
  rw [hlookup]
  simp [hver, hdig]

/-- A matching reference loads successfully. -/
theorem load_success
    (hashFn : DigestInput → String) (lookup : String → Option StoredObject)
    (ref : ObjectRef) (stored : StoredObject)
    (hlookup : lookup ref.objectId = some stored)
    (hvalid : ObjectRefValid hashFn ref stored) :
    loadObjectByRefChecked hashFn lookup ref = .ok stored :=
  (load_ok_iff_valid hashFn lookup ref stored hlookup).2 hvalid

/-! ## Digest commitment to the version -/

/-- The accepted predicate forces the reference digest to be the current
stored digest. -/
theorem objectRefValid_digest
    (hashFn : DigestInput → String) {ref : ObjectRef} {stored : StoredObject}
    (h : ObjectRefValid hashFn ref stored) :
    ref.digest = storedDigest hashFn stored :=
  h.2

/-- Equal stored digests determine equal versions under a version-injective
hash. -/
theorem digest_version_determined
    (hashFn : DigestInput → String) (hinj : VersionInjective hashFn)
    {a b : StoredObject} (h : storedDigest hashFn a = storedDigest hashFn b) :
    a.version = b.version := by
  have hinput : hashFn (digestInput a) = hashFn (digestInput b) := h
  have := hinj (digestInput a) (digestInput b) hinput
  simpa [digestInput] using this

/-- **Stale-digest rejection.** A reference whose digest commits to an older
object state (`old`) cannot be accepted against the current state (`current`)
once the version changed. This is the property the bare predicate model could
not state, because it did not tie the digest to the version. -/
theorem stale_version_digest_rejected
    (hashFn : DigestInput → String) (hinj : VersionInjective hashFn)
    {ref : ObjectRef} {old current : StoredObject}
    (href : ref.digest = storedDigest hashFn old)
    (hver : old.version ≠ current.version) :
    ¬ ObjectRefValid hashFn ref current := by
  intro hvalid
  have hcurrent : ref.digest = storedDigest hashFn current := objectRefValid_digest hashFn hvalid
  have heq : storedDigest hashFn old = storedDigest hashFn current := by
    rw [← href, hcurrent]
  exact hver (digest_version_determined hashFn hinj heq)

/-! ## The shared-object bug (`expected 1, found 3`) -/

/-- The shared object used throughout the regression: stored version advanced
to `current`, but it is still tagged `Shared { initial_shared_version := initial }`. -/
def advancedShared (initial current : Nat) : StoredObject :=
  { id := "obj"
    version := current
    ownerKind := .shared initial
    typeName := "T"
    data := [] }

/-- The fixed rule accepts a shared reference that carries
`initial_shared_version` (not the advanced stored version) together with the
current stored digest. This is exactly the `expected 1, found 3` case, now
resolved. -/
theorem shared_mutated_version_accepted
    (hashFn : DigestInput → String) {initial current : Nat}
    (_hadvanced : current ≠ initial) :
    ObjectRefValid hashFn
      ({ objectId := "obj"
         version := initial
         digest := storedDigest hashFn (advancedShared initial current) } : ObjectRef)
      (advancedShared initial current) := by
  unfold ObjectRefValid checkedVersion advancedShared
  simp

/-- The pre-fix rule wrongly rejects the same valid shared reference because it
compared against the advanced stored version. -/
theorem buggy_rule_rejects_shared_mutated_version
    (hashFn : DigestInput → String) {initial current : Nat}
    (hadvanced : current ≠ initial) :
    ¬ BuggyObjectRefValid hashFn
      ({ objectId := "obj"
         version := initial
         digest := storedDigest hashFn (advancedShared initial current) } : ObjectRef)
      (advancedShared initial current) := by
  unfold BuggyObjectRefValid advancedShared
  rintro ⟨hv, _⟩
  exact hadvanced hv.symm

/-! ## Machine-readable line anchors

These anchors let `scripts/CheckObjectRefAnchors.lean` detect shifted or
deleted Rust ranges. As with the supply apply mirror, passing the check means
the markers still occur in the declared ranges; it does not prove the initial
transcription faithful. -/

/-- A line anchor into the Rust object-ref / digest code. -/
structure ObjectRefAnchor where
  file : String
  first : Nat
  last : Nat
  label : String
  marker : String
  deriving Repr, DecidableEq

def anchorStoredObject : ObjectRefAnchor :=
  ⟨"src/storage/object_storage.rs", 62, 70,
    "StoredObject fields", "pub struct StoredObject"⟩

def anchorStoredDigest : ObjectRefAnchor :=
  ⟨"src/storage/object_storage.rs", 78, 80,
    "StoredObject::digest -> object_digest_v1", "object_digest_v1"⟩

def anchorOwnerKind : ObjectRefAnchor :=
  ⟨"../../../crates/kanari-types/src/transaction/objects.rs", 9, 21,
    "ObjectOwnerKind variants", "pub enum ObjectOwnerKind"⟩

def anchorObjectDigestV1 : ObjectRefAnchor :=
  ⟨"../../../crates/kanari-types/src/transaction/objects.rs", 148, 183,
    "canonical object digest", "pub fn object_digest_v1"⟩

def anchorObjectRef : ObjectRefAnchor :=
  ⟨"../../../crates/kanari-types/src/transaction/objects.rs", 190, 195,
    "ObjectRef fields", "pub struct ObjectRef"⟩

def anchorRuntimeDigest : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 387, 389,
    "runtime object_digest adapter", "fn object_digest"⟩

def anchorLoadFn : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 391, 391,
    "load_object_by_ref_checked signature", "fn load_object_by_ref_checked"⟩

def anchorLookup : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 392, 395,
    "lookup miss path", "was not found"⟩

def anchorSharedMatch : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 397, 397,
    "shared owner branch", "ObjectOwnerKind::Shared"⟩

def anchorSharedVersion : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 398, 404,
    "shared version check uses initial_shared_version", "initial_shared_version"⟩

def anchorSharedDigest : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 405, 413,
    "shared digest check", "digest mismatch"⟩

def anchorSharedReturn : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 414, 414,
    "shared early return", "return Ok(stored_obj)"⟩

def anchorNonSharedVersion : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 417, 423,
    "non-shared version check", "stored_obj.version == object_ref.version"⟩

def anchorNonSharedDigest : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 424, 431,
    "non-shared digest check", "digest mismatch"⟩

def anchorNonSharedReturn : ObjectRefAnchor :=
  ⟨"src/move_runtime/mod.rs", 432, 432,
    "non-shared return", "Ok(stored_obj)"⟩

/-- All object-ref / digest anchors, checked by `scripts/CheckObjectRefAnchors.lean`. -/
def objectRefAnchors : List ObjectRefAnchor :=
  [anchorStoredObject, anchorStoredDigest, anchorOwnerKind, anchorObjectDigestV1,
   anchorObjectRef, anchorRuntimeDigest, anchorLoadFn, anchorLookup, anchorSharedMatch,
   anchorSharedVersion, anchorSharedDigest, anchorSharedReturn, anchorNonSharedVersion,
   anchorNonSharedDigest, anchorNonSharedReturn]

theorem objectRefAnchors_wellFormed :
    ∀ a ∈ objectRefAnchors, a.first ≤ a.last := by
  decide

end Runtime

end KanariMoveRuntime
