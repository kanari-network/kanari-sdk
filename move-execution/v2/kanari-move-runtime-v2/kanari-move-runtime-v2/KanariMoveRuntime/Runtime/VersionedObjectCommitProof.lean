module

public import KanariMoveRuntime.Model.VersionedObjectStore

/-!
# Proofs for the v2 commit/prune guards

These theorems match the Rust guards added for versioned objects:

- commit is rejected if a latest pointer targets a missing blob
- commit is rejected if that blob is deleted in the same batch
- prune skips an object when the latest pointer version is not in the scanned set
- save/delete keep the local pointer/blob relationship in a sane state
- delete records a tombstone, so recreate is blocked (matches delete_object_overlay + apply_changes tombstone check)
-/

@[expose] public section

namespace KanariMoveRuntime.Runtime

open KanariMoveRuntime.VersionedObjects
open KanariMoveRuntime.VersionedObjects.ObjStore

theorem commit_guard_rejects_missing_blob
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hMissing : s.blob id v = none) :
    pointerUpdateAllowed s false false id v = false :=
  pointerUpdateAllowed_false_when_missing s id v hMissing

theorem commit_guard_rejects_blob_deleted_in_batch
    (s : ObjStore) (batchHasBlob : Bool) (id : ObjectId) (v : Version) :
    pointerUpdateAllowed s batchHasBlob true id v = false :=
  pointerUpdateAllowed_false_when_deleted_in_batch s batchHasBlob id v

theorem commit_pointer_guard_missing_blob
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hMissing : s.blob id v = none) :
    commitPointerGuard s false false id v = .rejectMissingBlob :=
  commitPointerGuard_missing s id v hMissing

theorem commit_pointer_guard_deleted_blob
    (s : ObjStore) (batchHasBlob : Bool) (id : ObjectId) (v : Version) :
    commitPointerGuard s batchHasBlob true id v = .rejectDeletedBlob :=
  commitPointerGuard_deleted_in_batch s batchHasBlob id v

theorem save_then_pointer_sound_local
    (s : ObjStore) (id : ObjectId) (obj : StoredObject) :
    (saveObjectRecord s id obj).pointer id = some obj.version ∧
      (saveObjectRecord s id obj).blob id obj.version = some obj := by
  constructor
  · exact saveObjectRecord_pointer s id obj
  · exact saveObjectRecord_blob s id obj

theorem delete_overlay_clears_pointer
    (s : ObjStore) (id : ObjectId) :
    (deleteObjectOverlay s id).pointer id = none :=
  deleteObjectOverlay_pointer_none s id

theorem delete_overlay_preserves_blob
    (s : ObjStore) (id : ObjectId) (v : Version) :
    (deleteObjectOverlay s id).blob id v = s.blob id v :=
  deleteObjectOverlay_preserves_blob s id v

theorem apply_delete_then_no_live_pointer
    (s : ObjStore) (id : ObjectId) (v : Version) :
    (applyDelete s id v).pointer id = none :=
  applyDelete_pointer_none s id v

theorem apply_delete_then_blocks_recreate
    (s : ObjStore) (id : ObjectId) (v : Version) :
    canCreate (applyDelete s id v) id = false :=
  applyDelete_blocks_create s id v

theorem roots_load_missing_blob_when_pointer_dangles
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hPtr : s.pointer id = some v) (hMissing : s.blob id v = none) :
    loadLatest s id = .missingBlob v :=
  loadLatest_missingBlob_of_dangling_pointer s id v hPtr hMissing

theorem roots_load_live_when_pointer_sound
    (s : ObjStore) (id : ObjectId) (v : Version)
    (hSound : PointerSound s) (hPtr : s.pointer id = some v) :
    ∃ obj, loadLatest s id = .live obj :=
  loadLatest_live_of_pointerSound s id v hSound hPtr

theorem prune_preserves_latest_pointer_value
    (s : ObjStore) (id : ObjectId) (versions : List Version) :
    let deletes := pruneDeletes (s.pointer id) versions
    (applyPrune s id deletes).pointer id = s.pointer id := by
  simp [applyPrune, pointer]

theorem prune_fail_safe_missing_latest_pointer_version
    (v : Version) (versions : List Version)
    (hMissing : v ∉ versions) :
    pruneDeletes (some v) versions = [] :=
  pruneDeletes_failSafe_missingLatest v versions hMissing

end KanariMoveRuntime.Runtime
