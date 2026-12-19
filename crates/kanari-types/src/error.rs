// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result as AnyhowResult;
use std::error::Error as StdError;
use thiserror::Error;

/// Owned error node preserving a wrapped error's message as the `source`
/// of a generic `OperationFailed`. Used by the generic `typed()` path,
/// where the underlying error type may not be boxable as a `'static` std
/// error (for example `PoisonError<Guard<'_, T>>` or `anyhow::Error`).
/// Callers with a concrete `'static` std error should use
/// [`KanariError::operation_failed`] to preserve the real source chain.
#[derive(Debug)]
struct StoredError(String);

impl std::fmt::Display for StoredError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl StdError for StoredError {}

/// Shared error type for small invariant / unwrap-style helpers used across Kanari crates.
#[derive(Error, Debug)]
pub enum KanariError {
    #[error("Missing required value: {0}")]
    MissingValue(String),

    #[error("Operation failed: {context}: {source}")]
    OperationFailed {
        context: String,
        #[source]
        source: Box<dyn StdError + Send + Sync>,
    },

    #[error("Kanari invariant violated: {0}")]
    InvariantViolation(String),
}

impl KanariError {
    /// Construct a missing-value error.
    pub fn missing(message: impl Into<String>) -> Self {
        KanariError::MissingValue(message.into())
    }

    /// Construct an invariant-violation error.
    pub fn invariant_violation(message: impl Into<String>) -> Self {
        KanariError::InvariantViolation(message.into())
    }

    /// Wrap an underlying error with context, preserving the real source chain.
    /// Accepts any error convertible into a boxed std error (including `anyhow::Error`).
    pub fn operation_failed(
        context: impl Into<String>,
        source: impl Into<Box<dyn StdError + Send + Sync + 'static>>,
    ) -> Self {
        KanariError::OperationFailed { context: context.into(), source: source.into() }
    }

    /// Wrap an underlying error whose concrete type is not boxable as a
    /// `'static` std error (e.g. `PoisonError<Guard<'_, T>>`). The message
    /// is preserved as the source node.
    pub fn operation_failed_msg(
        context: impl Into<String>,
        details: impl std::fmt::Display,
    ) -> Self {
        KanariError::OperationFailed {
            context: context.into(),
            source: Box::new(StoredError(details.to_string())),
        }
    }
}

impl From<std::io::Error> for KanariError {
    fn from(source: std::io::Error) -> Self {
        KanariError::operation_failed("I/O error", source)
    }
}

impl From<serde_json::Error> for KanariError {
    fn from(source: serde_json::Error) -> Self {
        KanariError::operation_failed("JSON error", source)
    }
}

impl From<bcs::Error> for KanariError {
    fn from(source: bcs::Error) -> Self {
        KanariError::operation_failed("BCS error", source)
    }
}

impl From<anyhow::Error> for KanariError {
    fn from(source: anyhow::Error) -> Self {
        // Preserve the anyhow error's full chain/display via its boxed
        // std::error::Error conversion (anyhow::Error itself is not `StdError`).
        KanariError::operation_failed("operation error", source)
    }
}

pub type Result<T> = std::result::Result<T, KanariError>;

/// Shared helpers for places where runtime code needs a short, consistent
/// replacement for ad-hoc `unwrap()` / `expect()` calls. Messages may be
/// static strings or dynamically formatted context.
pub trait KanariUnwrapExt<T> {
    /// Convert a missing/failing value into an anyhow error with stable context.
    fn require(self, message: impl Into<String>) -> AnyhowResult<T>;

    /// Convert a missing/failing value into a typed Kanari error, preserving the source.
    fn typed(self, message: impl Into<String>) -> Result<T>;

    /// Panic with a consistent invariant message for places that are intentionally infallible.
    fn invariant(self, message: impl Into<String>) -> T;
}

impl<T> KanariUnwrapExt<T> for Option<T> {
    fn require(self, message: impl Into<String>) -> AnyhowResult<T> {
        self.typed(message).map_err(Into::into)
    }

    fn typed(self, message: impl Into<String>) -> Result<T> {
        self.ok_or_else(|| KanariError::missing(message))
    }

    fn invariant(self, message: impl Into<String>) -> T {
        match self {
            Some(value) => value,
            None => panic!("{}", KanariError::invariant_violation(message)),
        }
    }
}

impl<T, E> KanariUnwrapExt<T> for std::result::Result<T, E>
where
    E: std::fmt::Display,
{
    fn require(self, message: impl Into<String>) -> AnyhowResult<T> {
        self.typed(message).map_err(Into::into)
    }

    fn typed(self, message: impl Into<String>) -> Result<T> {
        // `E` may be non-`'static` (e.g. PoisonError<Guard<'_, T>>) or not
        // directly boxable here. Preserve its message as the source node so
        // callers still see the real cause.
        self.map_err(|error| KanariError::operation_failed_msg(message, error))
    }

    fn invariant(self, message: impl Into<String>) -> T {
        match self {
            Ok(value) => value,
            Err(error) => {
                panic!(
                    "{}",
                    KanariError::invariant_violation(format!("{}: {error}", message.into()))
                )
            }
        }
    }
}

/// Fail-closed lock helpers for `Mutex<T>`.
pub trait LockExt<T> {
    fn lock_invariant(&self, message: impl Into<String>) -> std::sync::MutexGuard<'_, T>;
}

impl<T> LockExt<T> for std::sync::Mutex<T> {
    fn lock_invariant(&self, message: impl Into<String>) -> std::sync::MutexGuard<'_, T> {
        self.lock().unwrap_or_else(|e| {
            panic!("{}", KanariError::invariant_violation(format!("{}: {e}", message.into())))
        })
    }
}

/// Fail-closed lock helpers for `RwLock<T>`.
pub trait RwLockExt<T> {
    fn read_invariant(&self, message: impl Into<String>) -> std::sync::RwLockReadGuard<'_, T>;
    fn write_invariant(&self, message: impl Into<String>) -> std::sync::RwLockWriteGuard<'_, T>;
}

impl<T> RwLockExt<T> for std::sync::RwLock<T> {
    fn read_invariant(&self, message: impl Into<String>) -> std::sync::RwLockReadGuard<'_, T> {
        self.read().unwrap_or_else(|e| {
            panic!("{}", KanariError::invariant_violation(format!("{}: {e}", message.into())))
        })
    }

    fn write_invariant(&self, message: impl Into<String>) -> std::sync::RwLockWriteGuard<'_, T> {
        self.write().unwrap_or_else(|e| {
            panic!("{}", KanariError::invariant_violation(format!("{}: {e}", message.into())))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io;

    fn panic_text<F: FnOnce() -> T, T>(f: F) -> String {
        match std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)) {
            Ok(_) => panic!("expected panic"),
            Err(payload) => {
                if let Some(s) = payload.downcast_ref::<String>() {
                    s.clone()
                } else if let Some(s) = payload.downcast_ref::<&str>() {
                    (*s).to_string()
                } else {
                    String::new()
                }
            }
        }
    }

    #[test]
    fn display_formats_are_stable() {
        assert_eq!(
            KanariError::MissingValue("tx hash".to_string()).to_string(),
            "Missing required value: tx hash"
        );
        assert_eq!(
            KanariError::InvariantViolation("boom".to_string()).to_string(),
            "Kanari invariant violated: boom"
        );
        let err = KanariError::operation_failed(
            "load state",
            io::Error::new(io::ErrorKind::NotFound, "missing file"),
        );
        assert_eq!(err.to_string(), "Operation failed: load state: missing file");
    }

    #[test]
    fn operation_failed_preserves_source_chain() {
        let err: KanariError = io::Error::new(io::ErrorKind::PermissionDenied, "denied").into();
        let source = err.source().expect("source preserved");
        assert_eq!(source.to_string(), "denied");
        assert!(source.downcast_ref::<io::Error>().is_some());
    }

    #[test]
    fn typed_preserves_source_and_context() {
        let err = Err::<(), _>(io::Error::new(io::ErrorKind::InvalidData, "bad bytes"))
            .typed("parse checkpoint")
            .unwrap_err();
        assert!(err.to_string().contains("parse checkpoint"));
        assert!(err.to_string().contains("bad bytes"));
        assert!(err.source().is_some());
    }

    #[test]
    fn from_conversions_keep_source() {
        let json_err: KanariError = serde_json::from_slice::<i32>(b"{").unwrap_err().into();
        assert!(json_err.source().is_some());
        assert!(json_err.source().unwrap().downcast_ref::<serde_json::Error>().is_some());

        let bcs_err: KanariError = bcs::from_bytes::<u64>(&[1]).unwrap_err().into();
        assert!(bcs_err.source().is_some());
        assert!(bcs_err.source().unwrap().downcast_ref::<bcs::Error>().is_some());

        let io_err: KanariError = io::Error::other("disk gone").into();
        assert_eq!(io_err.to_string(), "Operation failed: I/O error: disk gone");
        assert!(io_err.source().unwrap().is::<io::Error>());

        let anyhow_err: KanariError = anyhow::anyhow!("ctx").into();
        assert!(anyhow_err.to_string().contains("operation error"));
        assert!(anyhow_err.to_string().contains("ctx"));
        assert!(anyhow_err.source().is_some());
    }

    #[test]
    fn require_reports_missing_with_dynamic_context() {
        let err = Option::<i32>::None.require(format!("missing {}", "tx hash")).unwrap_err();
        assert!(err.to_string().contains("tx hash"));
    }

    #[test]
    fn invariant_panics_are_consistent() {
        let opt = panic_text(|| Option::<i32>::None.invariant(format!("missing {}", "id")));
        assert_eq!(opt, "Kanari invariant violated: missing id");
        let res = panic_text(|| {
            Err::<i32, _>(io::Error::other("disk gone")).invariant("load checkpoint")
        });
        assert!(res.starts_with("Kanari invariant violated: load checkpoint: "), "{res}");
        assert!(res.contains("disk gone"), "{res}");
    }

    #[test]
    fn invariant_success_paths() {
        assert_eq!(Some(3).invariant("present"), 3);
        assert_eq!(Ok::<i32, io::Error>(4).invariant("ok"), 4);
    }

    #[test]
    fn lock_ext_fail_closed_on_poison() {
        use std::sync::{Arc, Mutex, RwLock};
        let m = Arc::new(Mutex::new(1u8));
        let m2 = m.clone();
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("boom");
        })
        .join();
        assert!(
            panic_text(|| {
                drop(m.lock_invariant("mutex ctx"));
            })
            .contains("mutex ctx")
        );

        let rw = Arc::new(RwLock::new(1u8));
        let rw2 = rw.clone();
        let _ = std::thread::spawn(move || {
            let _g = rw2.write().unwrap();
            panic!("boom");
        })
        .join();
        assert!(
            panic_text(|| {
                drop(rw.read_invariant("read ctx"));
            })
            .contains("read ctx")
        );
        assert!(
            panic_text(|| {
                drop(rw.write_invariant("write ctx"));
            })
            .contains("write ctx")
        );
    }

    #[test]
    fn constructors_and_msg_preserve_context() {
        let missing = KanariError::missing("account");
        assert_eq!(missing.to_string(), "Missing required value: account");

        let inv = KanariError::invariant_violation("broken");
        assert_eq!(inv.to_string(), "Kanari invariant violated: broken");

        let msg = KanariError::operation_failed_msg("lock", "poisoned guard");
        assert_eq!(msg.to_string(), "Operation failed: lock: poisoned guard");
        assert_eq!(msg.source().unwrap().to_string(), "poisoned guard");

        // operation_failed accepts anyhow::Error (not StdError).
        let anyhow_err = KanariError::operation_failed("ctx", anyhow::anyhow!("root cause"));
        assert!(anyhow_err.to_string().contains("root cause"));
        assert!(anyhow_err.source().is_some());
    }
}
