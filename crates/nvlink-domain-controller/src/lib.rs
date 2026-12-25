/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Shared controller infrastructure for NVLink Domain ingestion and maintenance.

mod context;
mod created;
mod deleting;
mod discovering;
mod error_state;
mod fabric_manager;
mod firmware;
mod firmware_consistency;
mod handler;
mod io;
mod maintenance;
mod nmx;
mod nvos;
mod ready;
mod reconcile;
mod termination;
mod validating;

pub use context::{NvLinkDomainStateHandlerContext, NvLinkDomainStateHandlerServices};
pub use handler::NvLinkDomainStateHandler;
pub use io::NvLinkDomainStateControllerIO;
pub use reconcile::reconcile_default_domains;

#[cfg(test)]
mod tests;
