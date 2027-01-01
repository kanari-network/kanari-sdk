module

public import Std

/-!
# Versioned object store (v2)

Small Lean model for the Rust versioned-object layout:

- `objectv:<id>:<v>` stores a versioned object blob.
- `object_latest:<id>` points to the latest live version.
- A live object means the latest pointer exists and that blob exists.

Rust code this follows:
- `crates/kanari-move-runtime-v2/src/state/access.rs` (`save_object_record`, `delete_object_overlay`)
- `crates/kanari-move-runtime-v2/src/state/commit.rs` (commit guard for pointer/blob mismatch)
- `crates/kanari-move-runtime-v2/src/state/roots.rs` (loads by latest pointer)
- `crates/kanari-storage/src/persistent_store.rs` (`retention_deletes`, prune)

This is only a model of those safety checks, not a proof of the whole Rust runtime.
-/

@[expose] public section

namespace KanariMoveRuntime.VersionedObjects

abbrev ObjectId := String
abbrev Version := Nat

structure StoredObject where
  version : Version
  bytes : List UInt8
deriving Repr, DecidableEq

structure ObjStore where
  blobs : ObjectId -> Version -> Option StoredObject
  latest : ObjectId -> Option Version
  tombstoneVersion : ObjectId -> Option Version

namespace ObjStore

def empty : ObjStore :=
  { blobs := fun _ _ => none
    latest := fun _ => none
    tombstoneVersion := fun _ => none }

def blob (s : ObjStore) (id : ObjectId) (v : Version) : Option StoredObject :=
  s.blobs id v

def pointer (s : ObjStore) (id : ObjectId) : Option Version :=
  s.latest id

def setBlob (s : ObjStore) (id : ObjectId) (v : Version) (obj : StoredObject) : ObjStore :=
  { s with blobs := fun i w => if i = id && w = v then some obj else s.blobs i w }

def setPointer (s : ObjStore) (id : ObjectId) (v : Version) : ObjStore :=
  { s with latest := fun i => if i = id then some v else s.latest i }

def clearPointer (s : ObjStore) (id : ObjectId) : ObjStore :=
  { s with latest := fun i => if i = id then none else s.latest i }

def setTombstone (s : ObjStore) (id : ObjectId) (v : Version) : ObjStore :=
  { s with tombstoneVersion := fun i => if i = id then some v else s.tombstoneVersion i }

def tombstone (s : ObjStore) (id : ObjectId) : Option Version :=
  s.tombstoneVersion id

def deleteBlob (s : ObjStore) (id : ObjectId) (v : Version) : ObjStore :=
  { s with blobs := fun i w => if i = id && w = v then none else s.blobs i w }

/-- Live object: latest pointer resolves to an existing versioned blob. -/
def Live (s : ObjStore) (id : ObjectId) (v : Version) : Prop :=
  s.pointer id = some v ∧ s.blob id v ≠ none

/-- I1: no dangling latest pointer. -/
def PointerSound (s : ObjStore) : Prop :=
  ∀ id v, s.pointer id = some v -> ∃ obj, s.blob id v = some obj

inductive LoadLatestResult where
  | none
  | live (obj : StoredObject)
  | missingBlob (v : Version)
  deriving Repr, DecidableEq

/-- Rust load path (roots/objects): resolve latest pointer, then require blob exists. -/
def loadLatest (s : ObjStore) (id : ObjectId) : LoadLatestResult :=
  match s.pointer id with
  | none => .none
  | some v =>
      match s.blob id v with
      | some obj => .live obj
      | none => .missingBlob v

/-- Save object record (Rust: save_object_record) writes blob and pointer together. -/
def saveObjectRecord (s : ObjStore) (id : ObjectId) (obj : StoredObject) : ObjStore :=
  (s.setBlob id obj.version obj).setPointer id obj.version

/-- Rust `delete_object_overlay`: removes latest pointer only; versioned blobs remain. -/
def deleteObjectOverlay (s : ObjStore) (id : ObjectId) : ObjStore :=
  s.clearPointer id

/-- Rust apply delete path: record tombstone then remove pointer (overlay delete). -/
def applyDelete (s : ObjStore) (id : ObjectId) (deletedVersion : Version) : ObjStore :=
  (s.setTombstone id deletedVersion).deleteObjectOverlay id

/-- Rust rejects recreate when tombstone exists (`DeletedObjectRecord`). -/
def canCreate (s : ObjStore) (id : ObjectId) : Bool :=
  match s.tombstone id with
  | some _ => false
  | none => true

inductive CommitGuardResult where
  | ok
  | rejectMissingBlob
  | rejectDeletedBlob
  deriving Repr, DecidableEq

/-- 1:1 model of the Rust commit.rs pointer/blob guard:
- if blob is deleted in same batch => reject
- else if blob is present in updates => ok
- else if blob exists in store => ok
- else reject missing blob -/
def commitPointerGuard
    (store : ObjStore) (batchHasBlob batchDeletesBlob : Bool) (id : ObjectId) (v : Version) : CommitGuardResult :=
  if batchDeletesBlob then
    .rejectDeletedBlob
  else if batchHasBlob then
    .ok
  else
    match store.blob id v with
    | some _ => .ok
    | none => .rejectMissingBlob

def pointerUpdateAllowed
    (store : ObjStore) (batchHasBlob batchDeletesBlob : Bool) (id : ObjectId) (v : Version) : Bool :=
  match commitPointerGuard store batchHasBlob batchDeletesBlob id v with
  | .ok => true
  | _ => false

theorem saveObjectRecord_pointer (s : ObjStore) (id : ObjectId) (obj : StoredObject) :
    (saveObjectRecord s id obj).pointer id = some obj.version := by
  simp [saveObjectRecord, setPointer, setBlob, pointer]

theorem saveObjectRecord_blob (s : ObjStore) (id : ObjectId) (obj : StoredObject) :
    (saveObjectRecord s id obj).blob id obj.version = some obj := by
  simp [saveObjectRecord, setPointer, setBlob, blob]

theorem saveObjectRecord_live (s : ObjStore) (id : ObjectId) (obj : StoredObject) :
    Live (saveObjectRecord s id obj) id obj.version := by
  constructor
  · exact saveObjectRecord_pointer s id obj
  · simp [saveObjectRecord_blob]

theorem deleteObjectOverlay_pointer_none (s : ObjStore) (id : ObjectId) :
    (deleteObjectOverlay s id).pointer id = none := by
  simp [deleteObjectOverlay, clearPointer, pointer]

theorem deleteObjectOverlay_preserves_blob (s : ObjStore) (id : ObjectId) (v : Version) :
    (deleteObjectOverlay s id).blob id v = s.blob id v := by
  simp [deleteObjectOverlay, clearPointer, blob]

theorem applyDelete_pointer_none (s : ObjStore) (id : ObjectId) (v : Version) :
    (applyDelete s id v).pointer id = none := by
  simp [applyDelete, deleteObjectOverlay, clearPointer, pointer, setTombstone]

theorem applyDelete_preserves_blob (s : ObjStore) (id : ObjectId) (v w : Version) :
    (applyDelete s id v).blob id w = s.blob id w := by
  simp [applyDelete, deleteObjectOverlay, clearPointer, blob, setTombstone]

theorem applyDelete_sets_tombstone (s : ObjStore) (id : ObjectId) (v : Version) :
    (applyDelete s id v).tombstone id = some v := by
  simp [applyDelete, deleteObjectOverlay, clearPointer, setTombstone, tombstone]

theorem applyDelete_blocks_create (s : ObjStore) (id : ObjectId) (v : Version) :
    canCreate (applyDelete s id v) id = false := by
  simp [canCreate, applyDelete_sets_tombstone]

/-- Prune decision (Rust: retention_deletes), keep_history parameterized.
- live pointer: keep latest + newest `keepHistory` older versions
- deleted object (no pointer): keep newest `max 1 keepHistory` versions
- latest pointer missing from scanned set: fail-safe, delete nothing -/
def pruneDeletes (latest : Option Version) (versions : List Version) (keepHistory : Nat := 1) : List Version :=
  match latest with
  | none =>
      let keepN := Nat.max 1 keepHistory
      let keep := (versions.reverse.take keepN)
      versions.filter (fun v => !(keep.contains v))
  | some vLatest =>
      if versions.contains vLatest then
        let keepOlder := (versions.reverse.filter (fun v => decide (v != vLatest))).take keepHistory
        let keep := vLatest :: keepOlder
        versions.filter (fun v => !(keep.contains v))
      else
        [] -- fail-safe: do not delete anything

theorem pruneDeletes_keeps_latest (v : Version) (versions : List Version) :
    v ∈ versions -> v ∉ pruneDeletes (some v) versions := by
  intro hv
  simp [pruneDeletes, hv]

theorem pruneDeletes_keeps_latest_keepHistory (v : Version) (versions : List Version) (keepHistory : Nat) :
    v ∈ versions -> v ∉ pruneDeletes (some v) versions keepHistory := by
  intro hv
  simp [pruneDeletes, hv]

theorem pruneDeletes_failSafe_missingLatest (v : Version) (versions : List Version) :
    v ∉ versions -> pruneDeletes (some v) versions = [] := by
  intro hv
  simp [pruneDeletes, hv]

def applyPrune (s : ObjStore) (id : ObjectId) (deletes : List Version) : ObjStore :=
  { s with blobs := fun i w => if i = id && deletes.contains w then none else s.blobs i w }

theorem applyPrune_preserves_pointer (s : ObjStore) (id delId : ObjectId) (deletes : List Version) :
    (applyPrune s delId deletes).pointer id = s.pointer id := by
  simp [applyPrune, pointer]

theorem applyPrune_preserves_latest_when_not_deleted
    (s : ObjStore) (id : ObjectId) (v : Version) (deletes : List Version)
    (hNotDel : v ∉ deletes) :
    (applyPrune s id deletes).blob id v = s.blob id v := by
  simp [applyPrune, blob, hNotDel]

theorem pointerUpdateAllowed_false_when_missing
    (store : ObjStore) (id : ObjectId) (v : Version)
    (hMissing : store.blob id v = none) :
    pointerUpdateAllowed store false false id v = false := by
  simp [pointerUpdateAllowed, commitPointerGuard, hMissing]

theorem pointerUpdateAllowed_false_when_deleted_in_batch
    (store : ObjStore) (batchHasBlob : Bool) (id : ObjectId) (v : Version) :
    pointerUpdateAllowed store batchHasBlob true id v = false := by
  simp [pointerUpdateAllowed, commitPointerGuard]

theorem commitPointerGuard_missing
    (store : ObjStore) (id : ObjectId) (v : Version)
    (hMissing : store.blob id v = none) :
    commitPointerGuard store false false id v = .rejectMissingBlob := by
  simp [commitPointerGuard, hMissing]

theorem commitPointerGuard_deleted_in_batch
    (store : ObjStore) (batchHasBlob : Bool) (id : ObjectId) (v : Version) :
    commitPointerGuard store batchHasBlob true id v = .rejectDeletedBlob := by
  simp [commitPointerGuard]

theorem loadLatest_missingBlob_of_dangling_pointer
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hPtr : s.pointer id = some v) (hMissing : s.blob id v = none) :
    loadLatest s id = .missingBlob v := by
  simp [loadLatest, hPtr, hMissing]

theorem loadLatest_live_of_pointerSound
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hSound : PointerSound s) (hPtr : s.pointer id = some v) :
    ∃ obj, loadLatest s id = .live obj := by
  rcases hSound id v hPtr with ⟨obj, hObj⟩
  exact ⟨obj, by simp [loadLatest, hPtr, hObj]⟩

end ObjStore

end KanariMoveRuntime.VersionedObjects
