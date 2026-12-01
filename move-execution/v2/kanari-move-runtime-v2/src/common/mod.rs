// Copyright (c) KanariNetwork, Inc.
// SPDX-License-Identifier: Apache-2.0

//! Shared spelling and decoding helpers.
//!
//! These helpers canonicalize object ids and build storage keys. They do not
//! own state: the authority is always the object payload addressed by an id.

pub mod balance;
pub mod ids;
pub mod keys;
