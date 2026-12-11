// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

// Blockchain transaction types, split by concern:
// - `signed`: [`SignedTransaction`] creation, signing and verification.
// - `native`: [`NativeCall`] fast-path for native KANARI transfers/burns.
// - `objects`: object/effect types (`ObjectRef`, `ObjectChange`, ...).
// - `kind`: the [`Transaction`] enum and its behavior.
// - `ptb`: programmable transaction block command/argument types.
// - `access_keys`: shared conflict/access-key resolution used by `kind`.
//
// Every name previously available as `kanari_types::transaction::X` is
// re-exported here, so downstream imports keep working unchanged.
mod access_keys;
mod kind;
mod native;
mod objects;
mod ptb;
mod signed;

pub use kind::Transaction;
pub use native::NativeCall;
pub use objects::{
    GasPayment, OBJECT_DIGEST_DOMAIN_V1, ObjectChange, ObjectChangeKind, ObjectGraphEdge,
    ObjectGraphEdgeKind, ObjectInput, ObjectOwnerKind, ObjectRef, PublishedModule,
    TransactionEffects, object_digest_v1,
};
pub use ptb::{
    MAX_PTB_COMMANDS, PtbArg, PtbBuilder, PtbBuilderArg, PtbCallHandle, PtbCommand, PtbMoveCall,
};
pub use signed::{SignedTransaction, VerifiedSignedTransaction};

#[cfg(test)]
mod tests;
