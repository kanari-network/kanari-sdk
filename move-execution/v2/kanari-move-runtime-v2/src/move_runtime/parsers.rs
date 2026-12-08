// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Type tag and argument parsers for Move entry functions.

use crate::changeset::ChangeSet;
use anyhow::{Result, bail};
use kanari_types::event::Event;
use move_core_types::effects::Op as MoveOp;

impl super::MoveRuntime {
    /// Parse VM effects into the canonical changeset.
    ///
    /// Only module writes are accepted. Kanari state is object-only: a Move
    /// package that reaches back into address-account global storage
    /// (`move_to` / `move_from` / `borrow_global`) is rejected here instead of
    /// being silently persisted as a parallel `resource:` ledger. Framework
    /// object mutations use by-value and `&mut T` object parameters.
    pub(crate) fn parse_move_changeset(
        &self,
        move_cs: &move_core_types::effects::ChangeSet,
        kanari_cs: &mut ChangeSet,
    ) -> Result<()> {
        for account_changes in move_cs.accounts().values() {
            if let Some((struct_tag, _)) = account_changes.resources().iter().next() {
                bail!(
                    "Move global storage is not supported: transaction attempted to write {struct_tag}; \
                     state must be represented as objects"
                );
            }
        }

        for (addr, account_changes) in move_cs.accounts() {
            for (module_name, op) in account_changes.modules() {
                let key = crate::common::keys::module_key(addr, module_name.as_str()).into_bytes();
                match op {
                    MoveOp::New(bytes) | MoveOp::Modify(bytes) => {
                        kanari_cs.record_move_write(key, Some(bytes.to_vec()));
                    }
                    MoveOp::Delete => kanari_cs.record_move_write(key, None),
                }
            }
        }

        Ok(())
    }

    pub(crate) fn parse_move_events(
        &self,
        events: &[move_core_types::effects::Event],
        kanari_cs: &mut ChangeSet,
    ) {
        for (key, sequence_number, type_tag, event_data) in events {
            kanari_cs.add_event(Event {
                key: key.clone(),
                sequence_number: *sequence_number,
                type_tag: type_tag.to_string(),
                event_data: event_data.clone(),
            });
        }
    }
}
