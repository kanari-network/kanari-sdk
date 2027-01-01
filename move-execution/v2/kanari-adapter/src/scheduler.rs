// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Parallel transaction scheduler with conflict detection.

use kanari_types::transaction::SignedTransaction;

/// Transaction scheduler used by deterministic checkpoint execution.
///
/// The scheduler only bounds speculative work. Safety is decided after execution from
/// resolver traces plus canonical effects; the engine serially retries conflicts.
pub struct TransactionScheduler;

impl TransactionScheduler {
    /// Bounds speculative memory, resolver traces, and retry amplification.
    pub const MAX_SPECULATIVE_WAVE_SIZE: usize = 128;

    #[must_use]
    pub const fn requires_serial_execution() -> bool {
        false
    }

    #[must_use]
    pub fn schedule(transactions: Vec<SignedTransaction>) -> Vec<Vec<SignedTransaction>> {
        Self::schedule_with_wave_size(transactions, Self::MAX_SPECULATIVE_WAVE_SIZE)
    }

    /// Like [`Self::schedule`], but the caller chooses the speculative wave
    /// size (e.g. scaled to the available runtime workers). The result is
    /// still a deterministic partition of the input order into waves of at
    /// most `wave_size` transactions; safety is unchanged because execution
    /// validates conflicts from canonical traces either way.
    #[must_use]
    pub fn schedule_with_wave_size(
        transactions: Vec<SignedTransaction>,
        wave_size: usize,
    ) -> Vec<Vec<SignedTransaction>> {
        // Optimistic scheduling: keep deterministic order, bound speculative wave size,
        // and let execution/commit validation detect real conflicts. This allows disjoint
        // shared-object transactions (including false-positive key conflicts) to execute in
        // parallel; true conflicts are retried serially by the executor in order.
        let wave_size = wave_size.max(1);
        let mut scheduled: Vec<Vec<SignedTransaction>> =
            Vec::with_capacity(transactions.len().div_ceil(wave_size));
        let mut current_wave = Vec::new();

        for signed_tx in transactions {
            if !current_wave.is_empty() && current_wave.len() >= wave_size {
                scheduled.push(std::mem::take(&mut current_wave));
            }
            current_wave.push(signed_tx);
        }

        if !current_wave.is_empty() {
            scheduled.push(current_wave);
        }

        scheduled
    }
}

#[cfg(test)]
#[path = "../tests/unit/scheduler_tests.rs"]
mod tests;
