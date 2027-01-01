module

public import KanariMoveRuntime.Model.VersionedObjectStore

/-!
# 1:1 model for apply object safety guards (Rust apply/core + apply_phases)

Rust correspondence:
- `state/apply/core.rs::apply_changes` order: deletions then created objects/gas/move writes.
- `state/apply/core.rs::apply_created_objects` skips create when id is in `deleted_objects` (same changeset create-then-delete must not resurrect).
- `state/apply/core.rs` gas adjustment writes `existing.version.saturating_add(1)`.
- `state/apply/apply_phases.rs::apply_deleted_objects` records tombstone then removes pointer.
-/

@[expose] public section

namespace KanariMoveRuntime.Runtime

open KanariMoveRuntime.VersionedObjects
open KanariMoveRuntime.VersionedObjects.ObjStore

def inDeletedSet (deleted : List ObjectId) (id : ObjectId) : Bool :=
  deleted.contains id

/-- Rust apply_changes order model: deletions are applied before creations. -/
def applyDeleteThenCreate
    (s : ObjStore) (id : ObjectId) (deletedVersion : Version) (created : Option StoredObject) (deletedIds : List ObjectId) : ObjStore :=
  let afterDelete := if inDeletedSet deletedIds id then applyDelete s id deletedVersion else s
  match created with
  | none => afterDelete
  | some obj =>
      if inDeletedSet deletedIds id then
        afterDelete -- Rust: continue / do not resurrect
      else
        saveObjectRecord afterDelete id obj

theorem create_then_delete_same_changeset_does_not_resurrect
    (s : ObjStore) (id : ObjectId) (deletedVersion : Version) (obj : StoredObject) :
    (applyDeleteThenCreate s id deletedVersion (some obj) [id]).pointer id = none := by
  simp [applyDeleteThenCreate, inDeletedSet, applyDelete_pointer_none]

theorem gas_adjusted_version_is_pre_plus_one (pre : Nat) : pre + 1 = Nat.succ pre := by
  simp [Nat.succ_eq_add_one]

def gasAdjustedVersion (existingVersion : Version) : Version :=
  existingVersion + 1

theorem gas_adjusted_version_ne_pre (pre : Version) :
    gasAdjustedVersion pre ≠ pre := by
  simp [gasAdjustedVersion]

/-- Rust apply_deleted_objects: record tombstone + delete overlay (pointer only). -/
def applyDeletedObject (s : ObjStore) (id : ObjectId) (deletedVersion : Version) : ObjStore :=
  applyDelete s id deletedVersion

theorem applyDeletedObject_removes_live_pointer
    (s : ObjStore) (id : ObjectId) (v : Version) :
    (applyDeletedObject s id v).pointer id = none := by
  simp [applyDeletedObject, applyDelete_pointer_none]

theorem applyDeletedObject_keeps_blob_history
    (s : ObjStore) (id : ObjectId) (v w : Version) :
    (applyDeletedObject s id v).blob id w = s.blob id w := by
  simp [applyDeletedObject, applyDelete_preserves_blob]

end KanariMoveRuntime.Runtime
