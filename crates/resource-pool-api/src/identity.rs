// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use tonic::Status;

use crate::v1::{Owner, PoolBinding};

impl PoolBinding {
    /// `validate` returns `InvalidArgument` for an empty or NUL-containing
    /// authority, pool, binding, or logical-pool identity. The strings are opaque
    /// UTF-8 and have no per-field length limit.
    pub fn validate(&self) -> Result<(), Status> {
        for (value, field) in [
            (&self.authority_id, "authority_id"),
            (&self.pool_id, "pool_id"),
            (&self.binding_id, "binding_id"),
            (&self.logical_pool, "logical_pool"),
        ] {
            validate_identifier(value, field)?;
        }
        Ok(())
    }
}

impl Owner {
    /// `validate` returns `InvalidArgument` for an empty or NUL-containing owner
    /// type, ID, or slot. It does not restrict the unsigned generation, including
    /// zero and `u64::MAX`.
    pub fn validate(&self) -> Result<(), Status> {
        for (value, field) in [
            (&self.owner_type, "owner_type"),
            (&self.owner_id, "owner_id"),
            (&self.slot, "slot"),
        ] {
            validate_identifier(value, field)?;
        }
        Ok(())
    }
}

/// `validate_identifier` checks one opaque provider identifier. Empty strings
/// and NUL return `InvalidArgument`; all other UTF-8 is preserved exactly.
/// `field` is a diagnostic label chosen by the caller, not the identifier value.
pub fn validate_identifier(value: &str, field: &str) -> Result<(), Status> {
    if value.is_empty() {
        return Err(Status::invalid_argument(format!("{field} is required")));
    }
    if value.contains('\0') {
        return Err(Status::invalid_argument(format!(
            "{field} cannot contain NUL"
        )));
    }
    Ok(())
}
