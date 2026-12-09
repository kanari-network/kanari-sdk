// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Supply invariant enforcement. Balances and supply are object-derived; no
//! owner ledger is consulted or updated here.

use super::{Result, StateManager};

impl StateManager {
    /// Supply invariant checks are always fail-closed. A corrupt supply must
    /// never boot or commit silently on any network.
    #[must_use]
    pub const fn supply_invariant_fail_fast_enabled() -> bool {
        true
    }

    /// Log and bail on a supply invariant violation.
    pub(crate) fn report_supply_invariant_violation(
        context: &str,
        error: &anyhow::Error,
    ) -> Result<()> {
        log::error!("[StateManager] Supply invariant check failed {context}: {error:#}");
        anyhow::bail!("Supply invariant check failed {context}: {error:#}")
    }
}
