// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Runtime guard configuration and health reporting.
//! This module defines the configuration for runtime guards that enforce safety and consistency in the blockchain engine.
//! It also provides functionality for generating health reports that include the status of supply invariants and other runtime checks.
//! The guards ensure that the engine operates correctly under various network conditions and configurations, while the health reports provide visibility into the current state of the runtime and any potential issues that may arise.
use super::{BlockchainEngine, DEFAULT_NETWORK, Result, StateManager, env};

/// Whether a production safety guard is required.
///
/// Purely network-derived: every network except the explicit `local`/`test`
/// modes always enforces the guard. There is deliberately no environment
/// override - a safety check that can be switched off by configuration is not
/// a safety check.
pub fn strict_guard_required(network: &str) -> bool {
    !(network.eq_ignore_ascii_case("local") || network.eq_ignore_ascii_case("test"))
}

/// Configuration flags controlling production runtime safety guards.
#[derive(Debug, Clone)]
pub struct RuntimeGuardConfig {
    pub network: String,
    pub fail_fast_supply_enabled: bool,
    pub strict_persistence_required: bool,
    pub strict_checkpoint_roots: bool,
    pub persistent_storage_available: bool,
}

/// Current health status of the runtime, including supply invariant checks.
#[derive(Debug, Clone)]
pub struct RuntimeHealthReport {
    pub guards: RuntimeGuardConfig,
    pub supply_invariants_ok: bool,
    pub supply_invariant_error: Option<String>,
}

impl RuntimeHealthReport {
    /// Returns a human-readable status string for the runtime health.
    #[must_use]
    pub const fn status(&self) -> &'static str {
        if self.supply_invariants_ok { "ok" } else { "degraded" }
    }
}

impl BlockchainEngine {
    /// Returns the name of the current network from the environment.
    #[must_use]
    pub fn network_name() -> String {
        env::var("KANARI_NETWORK").unwrap_or_else(|_| DEFAULT_NETWORK.to_string())
    }

    /// Returns whether strict persistent storage is required for this network.
    #[must_use]
    pub fn strict_persistence_required() -> bool {
        strict_guard_required(&Self::network_name())
    }

    /// Returns whether strict checkpoint root validation is required for this network.
    #[must_use]
    pub fn strict_checkpoint_roots_required() -> bool {
        strict_guard_required(&Self::network_name())
    }

    /// Returns whether fail-fast on supply invariant violations is enabled.
    #[must_use]
    pub const fn fail_fast_supply_enabled() -> bool {
        StateManager::supply_invariant_fail_fast_enabled()
    }

    /// Returns the current runtime guard configuration.
    #[must_use]
    pub fn runtime_guard_config(&self) -> RuntimeGuardConfig {
        RuntimeGuardConfig {
            network: Self::network_name(),
            fail_fast_supply_enabled: Self::fail_fast_supply_enabled(),
            strict_persistence_required: Self::strict_persistence_required(),
            strict_checkpoint_roots: Self::strict_checkpoint_roots_required(),
            persistent_storage_available: self.persistent_store.is_some(),
        }
    }

    /// Generates a health report including supply invariant validation.
    #[must_use]
    pub fn runtime_health_report(&self) -> RuntimeHealthReport {
        let supply_invariant_error =
            self.state_read().validate_supply_invariants().err().map(|e| e.to_string());

        RuntimeHealthReport {
            guards: self.runtime_guard_config(),
            supply_invariants_ok: supply_invariant_error.is_none(),
            supply_invariant_error,
        }
    }

    /// Validates runtime health and returns an error if any guard fails.
    pub fn validate_runtime_health(&self) -> Result<()> {
        let report = self.runtime_health_report();
        if let Some(error) = report.supply_invariant_error {
            anyhow::bail!(error);
        }

        if report.guards.strict_persistence_required && !report.guards.persistent_storage_available
        {
            anyhow::bail!("persistent storage is required but engine is running in-memory");
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::strict_guard_required;

    #[test]
    fn strict_guard_required_defaults_by_network() {
        assert!(!strict_guard_required("local"));
        assert!(!strict_guard_required("test"));
        assert!(strict_guard_required("mainnet"));
        assert!(strict_guard_required("testnet"));
        assert!(strict_guard_required("devnet"));
    }
}
