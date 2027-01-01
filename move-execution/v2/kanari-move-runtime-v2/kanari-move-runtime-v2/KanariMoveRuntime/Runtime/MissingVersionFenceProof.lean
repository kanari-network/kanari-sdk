module

public import Std

/-!
# 1:1 model for fail-closed missing-version fences (Rust changeset/common keys)

Rust correspondence:
- `changeset/changeset_access.rs` uses coarse fences when version is unknown.
- `common/keys.rs`: `delete_missing_version`, `dynamic_field_missing_version`.
-/

@[expose] public section

namespace KanariMoveRuntime.Runtime

inductive VersionFence where
  | versioned (version : Nat)
  | deleteMissingVersion
  | dynamicFieldMissingVersion
  deriving Repr, DecidableEq

def accessFence (knownVersion : Option Nat) (isDelete : Bool) : VersionFence :=
  match knownVersion with
  | some v => .versioned v
  | none => if isDelete then .deleteMissingVersion else .dynamicFieldMissingVersion

theorem unknown_delete_is_fail_closed :
    accessFence none true = .deleteMissingVersion := by
  simp [accessFence]

theorem unknown_dynamic_field_is_fail_closed :
    accessFence none false = .dynamicFieldMissingVersion := by
  simp [accessFence]

theorem known_version_uses_versioned_key (v : Nat) (isDelete : Bool) :
    accessFence (some v) isDelete = .versioned v := by
  simp [accessFence]

end KanariMoveRuntime.Runtime
