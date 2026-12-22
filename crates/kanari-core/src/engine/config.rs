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
    pub blockstm_estimation: bool,
    pub checkpoint_finalize_profile: bool,
    pub checkpoint_metadata_profile: bool,
    pub checkpoint_prepare_profile: bool,
    pub conflict_free_executor_profile: bool,
    pub dependency_apply_profile: bool,
    pub execution_waves_profile: bool,
    pub mempool_admission_profile: bool,
    pub owned_fastpath_audit_smt: bool,
    pub owned_fastpath_profile: bool,
    pub require_multi_authority: bool,
    pub verbose_startup: bool,
}

static CONFIG: OnceLock<EngineConfig> = OnceLock::new();

impl EngineConfig {
    /// Read every flag from the process environment.
    #[must_use]
    pub fn from_env() -> Self {
        use kanari_types::env::env_flag;
        Self {
            blockstm_estimation: env_flag("KANARI_BLOCKSTM_ESTIMATION"),
            checkpoint_finalize_profile: env_flag("KANARI_CHECKPOINT_FINALIZE_PROFILE"),
            checkpoint_metadata_profile: env_flag("KANARI_CHECKPOINT_METADATA_PROFILE"),
            checkpoint_prepare_profile: env_flag("KANARI_CHECKPOINT_PREPARE_PROFILE"),
            conflict_free_executor_profile: env_flag("KANARI_CONFLICT_FREE_EXECUTOR_PROFILE"),
            dependency_apply_profile: env_flag("KANARI_DEPENDENCY_APPLY_PROFILE"),
            execution_waves_profile: env_flag("KANARI_EXECUTION_WAVES_PROFILE"),
            mempool_admission_profile: env_flag("KANARI_MEMPOOL_ADMISSION_PROFILE"),
            owned_fastpath_audit_smt: env_flag("KANARI_OWNED_FASTPATH_AUDIT_SMT"),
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

    /// Typed lookup by the historical environment-variable name.
    /// `None` means the name is not part of the typed surface (callers fall
    /// back to a direct environment read for dynamic/unknown names).
    #[must_use]
    #[allow(clippy::match_same_arms)]
    pub fn flag(&self, name: &str) -> Option<bool> {
        Some(match name {
            "KANARI_BLOCKSTM_ESTIMATION" => self.blockstm_estimation,
            "KANARI_CHECKPOINT_FINALIZE_PROFILE" => self.checkpoint_finalize_profile,
            "KANARI_CHECKPOINT_METADATA_PROFILE" => self.checkpoint_metadata_profile,
            "KANARI_CHECKPOINT_PREPARE_PROFILE" => self.checkpoint_prepare_profile,
            "KANARI_CONFLICT_FREE_EXECUTOR_PROFILE" => self.conflict_free_executor_profile,
            "KANARI_DEPENDENCY_APPLY_PROFILE" => self.dependency_apply_profile,
            "KANARI_EXECUTION_WAVES_PROFILE" => self.execution_waves_profile,
            "KANARI_MEMPOOL_ADMISSION_PROFILE" => self.mempool_admission_profile,
            "KANARI_OWNED_FASTPATH_AUDIT_SMT" => self.owned_fastpath_audit_smt,
            "KANARI_OWNED_FASTPATH_PROFILE" => self.owned_fastpath_profile,
            "KANARI_REQUIRE_MULTI_AUTHORITY" => self.require_multi_authority,
            "KANARI_VERBOSE_STARTUP" => self.verbose_startup,
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn flag_lookup_covers_known_names_and_falls_back_for_unknown() {
        let config = super::EngineConfig::default();
        assert_eq!(config.flag("KANARI_BLOCKSTM_ESTIMATION"), Some(false));
        assert_eq!(config.flag("KANARI_UNKNOWN_FLAG"), None);
        // Removed safety-check bypass knobs must not be recognized.
        assert_eq!(config.flag("KANARI_OWNED_FASTPATH_STRICT_FINALIZE"), None);
        assert_eq!(config.flag("KANARI_VALIDATE_OWNED_FASTPATH_SUPPLY"), None);
    }
}
