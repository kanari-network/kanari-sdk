// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Process-wide engine configuration flags.
//!
//! Node startup may normalize a YAML configuration into the process
//! environment before any thread exists. Reading each flag once here removes
//! `std::env::var` (allocation + process env lock) from execution hot paths and
//! gives callers a typed surface instead of string-keyed lookups.

use std::sync::OnceLock;

/// Typed engine flags. Fields mirror the environment variables documented at
/// each accessor.
#[derive(Debug, Clone, Default)]
pub struct EngineConfig {
    /// Enable Block-STM estimation-based scheduling.
    pub blockstm_estimation: bool,
    /// Print timing for checkpoint finalization.
    pub checkpoint_finalize_profile: bool,
    /// Print timing for checkpoint metadata persistence.
    pub checkpoint_metadata_profile: bool,
    /// Print timing for checkpoint state preparation.
    pub checkpoint_prepare_profile: bool,
    /// Print timing for the conflict-free executor.
    pub conflict_free_executor_profile: bool,
    /// Print timing for dependency-graph application.
    pub dependency_apply_profile: bool,
    /// Print timing for execution-wave scheduling.
    pub execution_waves_profile: bool,
    /// Print timing for mempool admission.
    pub mempool_admission_profile: bool,
    /// Print timing for the owned-object fast path.
    pub owned_fastpath_profile: bool,
    /// Refuse checkpoint production unless multiple authorities are configured.
    pub require_multi_authority: bool,
    /// Verbose framework/module startup logging.
    pub verbose_startup: bool,
}

static CONFIG: OnceLock<EngineConfig> = OnceLock::new();

impl EngineConfig {
    /// Read every flag from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        use kanari_types::env::env_flag;
        Self {
            // Full-form Block-STM estimation is on by default: the whole
            // checkpoint batch runs as one logical wave, subdivided into
            // adaptive windows. Opt out with KANARI_BLOCKSTM_ESTIMATION_DISABLED=1.
            blockstm_estimation: !env_flag("KANARI_BLOCKSTM_ESTIMATION_DISABLED"),
            checkpoint_finalize_profile: env_flag("KANARI_CHECKPOINT_FINALIZE_PROFILE"),
            checkpoint_metadata_profile: env_flag("KANARI_CHECKPOINT_METADATA_PROFILE"),
            checkpoint_prepare_profile: env_flag("KANARI_CHECKPOINT_PREPARE_PROFILE"),
            conflict_free_executor_profile: env_flag("KANARI_CONFLICT_FREE_EXECUTOR_PROFILE"),
            dependency_apply_profile: env_flag("KANARI_DEPENDENCY_APPLY_PROFILE"),
            execution_waves_profile: env_flag("KANARI_EXECUTION_WAVES_PROFILE"),
            mempool_admission_profile: env_flag("KANARI_MEMPOOL_ADMISSION_PROFILE"),
            owned_fastpath_profile: env_flag("KANARI_OWNED_FASTPATH_PROFILE"),
            require_multi_authority: env_flag("KANARI_REQUIRE_MULTI_AUTHORITY"),
            verbose_startup: env_flag("KANARI_VERBOSE_STARTUP"),
        }
    }

    /// Process-wide configuration, initialized from the environment on first use.
    #[must_use]
    pub fn get() -> &'static Self {
        CONFIG.get_or_init(Self::from_env)
    }

    /// Install an explicit configuration before the first [`Self::get`] call.
    ///
    /// # Errors
    /// Returns the rejected configuration when one is already installed.
    pub fn install(config: Self) -> Result<(), Self> {
        CONFIG.set(config)
    }
}
