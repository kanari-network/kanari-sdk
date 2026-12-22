// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Process-wide runtime configuration.
//!
//! Node startup may normalize a YAML configuration into the process
//! environment before any thread exists. Reading each flag once here keeps hot
//! paths free of `std::env::var` (which allocates and takes the process env
//! lock) and gives callers one typed surface instead of scattered
//! string-keyed lookups.

use std::sync::OnceLock;

/// Typed runtime flags and tuning knobs.
#[derive(Debug, Clone, Default)]
pub struct RuntimeConfig {
    /// Print timing for canonical state-root computation.
    pub state_root_profile: bool,
    /// Print timing for changeset application.
    pub state_apply_profile: bool,
    /// Print timing for the pay-split fast apply.
    pub pay_split_apply_profile: bool,
    /// Run a strict supply audit after every applied changeset.
    pub post_apply_supply_audit: bool,
    /// Refuse to start when framework hash pins are missing.
    pub require_framework_hash_pin: bool,
    /// Verbose framework/module startup logging.
    pub verbose_startup: bool,
}

static CONFIG: OnceLock<RuntimeConfig> = OnceLock::new();

impl RuntimeConfig {
    /// Read every flag from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        use kanari_types::env::env_flag;
        Self {
            state_root_profile: env_flag("KANARI_STATE_ROOT_PROFILE"),
            state_apply_profile: env_flag("KANARI_STATE_APPLY_PROFILE"),
            pay_split_apply_profile: env_flag("KANARI_PAY_SPLIT_APPLY_PROFILE"),
            // Debug-only diagnostic: never active in release builds.
            post_apply_supply_audit: cfg!(debug_assertions)
                && env_flag("KANARI_POST_APPLY_SUPPLY_AUDIT"),
            require_framework_hash_pin: env_flag("KANARI_REQUIRE_FRAMEWORK_HASH_PIN"),
            verbose_startup: env_flag("KANARI_VERBOSE_STARTUP"),
        }
    }

    /// Process-wide configuration, initialized from the environment on first use.
    #[must_use]
    pub fn get() -> &'static Self {
        CONFIG.get_or_init(Self::from_env)
    }

    /// Install an explicit configuration (for example derived from a YAML node
    /// config) before the first [`Self::get`] call.
    ///
    /// # Errors
    /// Returns the rejected configuration when one is already installed.
    pub fn install(config: Self) -> Result<(), Self> {
        CONFIG.set(config)
    }
}
