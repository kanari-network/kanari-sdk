// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

use std::time::Duration;

/// HTTP / JSON-RPC server limits.
pub const MAX_RPC_BODY_BYTES: usize = 2 * 1024 * 1024;
pub const RPC_CONCURRENCY_LIMIT: usize = 128;
pub const RPC_TIMEOUT_SECS: u64 = 30;
pub const RPC_ROUTE_ROOT: &str = "/";
pub const RPC_ROUTE_RPC: &str = "/rpc";
pub const RPC_ROUTE_METRICS: &str = "/metrics";
pub const RPC_ROUTE_ZKLOGIN_PK: &str = "/zklogin/pk";
pub const RPC_ROUTE_ZKLOGIN_SALT: &str = "/zklogin/salt";
/// Max proving-key size served at `RPC_ROUTE_ZKLOGIN_PK` (current circuit PK is ~42 MiB).
pub const MAX_ZKLOGIN_PK_BYTES: usize = 64 * 1024 * 1024;
pub const JSON_MEDIA_TYPE: &str = "application/json";
pub const JSONRPC_VERSION: &str = kanari_rpc_api::JSONRPC_VERSION;
pub const DEFAULT_RPC_ID: u64 = 0;

/// Per-IP anti-spam fixed window.
pub const RPC_RATE_LIMIT_WINDOW: Duration = Duration::from_secs(1);
pub const RPC_RATE_LIMIT_PER_WINDOW: u32 = 200;
pub const RPC_RATE_LIMITER_MAX_TRACKED_IPS: usize = 10_000;
pub const RATE_LIMIT_ERROR_CODE: i32 = -32005;
/// JSON-RPC error code for a missing or invalid bearer token.
pub const UNAUTHORIZED_ERROR_CODE: i32 = -32001;
/// Default page size for object-listing RPC methods.
pub const DEFAULT_OBJECT_PAGE_SIZE: usize = 100;
/// Hard cap on a page, regardless of a client-supplied limit.
pub const MAX_OBJECT_PAGE_SIZE: usize = 1000;
pub const RATE_LIMIT_MESSAGE: &str = "Rate limit exceeded; retry later";

/// Common transaction/RPC defaults.
pub const DEFAULT_GAS_LIMIT: u64 = 100_000;
pub const DEFAULT_GAS_PRICE: u64 = 1;
pub const DEFAULT_NATIVE_TRANSFER_AMOUNT: u64 = 1_000_000;

/// RPC dispatch/runtime limits.
pub const VM_RPC_PERMIT_LIMIT: usize = 8;
pub const RPC_DISPATCH_PERMIT_LIMIT: usize = 32;
pub const RPC_DISPATCH_CAPACITY_ERROR: &str = "RPC execution capacity is temporarily exhausted";
pub const VM_RPC_CAPACITY_ERROR: &str = "VM RPC capacity is temporarily exhausted; retry later";
