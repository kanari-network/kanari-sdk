module

public import Std

/-!
# 1:1 model for Block-STM frontier ref guards (Rust blockstm.rs)

Rust correspondence:
- `frontier_ref_version_race`: declared object ref must still match committed frontier state.
- `frontier_changeset_refs_race`: resolved deleted-object refs (not declared inputs) must still
  match committed frontier state; same-tx create-then-delete is skipped.
-/

@[expose] public section

namespace KanariMoveRuntime.Runtime

abbrev ObjId := String
abbrev Version := Nat
abbrev Digest := String

structure FrontierObj where
  version : Version
  digest : Digest
  initialSharedVersion : Option Version
  deriving Repr, DecidableEq

structure DeclaredRef where
  objectId : ObjId
  version : Version
  digest : Digest
  isShared : Bool
  deriving Repr, DecidableEq

structure DeletedRef where
  objectId : ObjId
  version : Version
  digest : Digest
  deriving Repr, DecidableEq

inductive FrontierCheck where
  | ok
  | race (objectId : ObjId) (detail : String)
  deriving Repr, DecidableEq

def checkDeclaredRef (current : Option FrontierObj) (r : DeclaredRef) : FrontierCheck :=
  match current with
  | none => .race r.objectId "referenced object removed by a preceding transaction"
  | some stored =>
      if r.isShared then
        if r.version != stored.initialSharedVersion.getD r.version || stored.initialSharedVersion != some r.version then
          .race r.objectId "frontier shared version mismatch"
        else if r.digest != stored.digest then
          .race r.objectId "frontier shared digest mismatch"
        else
          .ok
      else
        if stored.version != r.version then
          .race r.objectId "frontier version mismatch"
        else if r.digest != stored.digest then
          .race r.objectId "frontier digest mismatch"
        else
          .ok

def checkDeletedRef (sameTxCreated : List ObjId) (current : Option FrontierObj) (r : DeletedRef) : FrontierCheck :=
  if sameTxCreated.contains r.objectId then
    .ok
  else
    match current with
    | none => .race r.objectId "referenced object removed by a preceding transaction"
    | some stored =>
        if stored.version != r.version then
          .race r.objectId "frontier deleted-ref version mismatch"
        else if r.digest != "" && stored.digest != r.digest then
          .race r.objectId "frontier deleted-ref digest mismatch"
        else
          .ok

theorem deleted_ref_same_tx_create_then_delete_ok
    (current : Option FrontierObj) (r : DeletedRef) :
    checkDeletedRef [r.objectId] current r = .ok := by
  simp [checkDeletedRef]

theorem declared_ref_missing_is_race (r : DeclaredRef) :
    checkDeclaredRef none r = .race r.objectId "referenced object removed by a preceding transaction" := by
  simp [checkDeclaredRef]

end KanariMoveRuntime.Runtime
