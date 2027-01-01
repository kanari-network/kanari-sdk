module

public import Std

/-!
# 1:1 model for versioned object access keys (Rust changeset/blockstm)

Rust correspondence:
- access/conflict identity uses versioned object key (`object:{id}:{version}`) when version is known.
- missing version uses fail-closed fence keys (modeled in MissingVersionFenceProof).
-/

@[expose] public section

namespace KanariMoveRuntime.Runtime

def versionedObjectAccessKey (id : String) (version : Nat) : String :=
  s!"object:{id}:{version}"

def versionedObjectAccessKeyLegacy (id : String) : String :=
  s!"object:{id}"

theorem versioned_access_key_includes_version (id : String) (v : Nat) :
    versionedObjectAccessKey id v = s!"object:{id}:{v}" := rfl

theorem legacy_access_key_has_no_version (id : String) :
    versionedObjectAccessKeyLegacy id = s!"object:{id}" := rfl

end KanariMoveRuntime.Runtime
