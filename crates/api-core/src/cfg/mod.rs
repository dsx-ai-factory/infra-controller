/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

/// `[node_auth.dsx]`: DSX workload-token authentication for DPF-deployed DPUs.
pub mod dsx_node_auth;
pub mod file;
pub mod load;
mod postgres;
mod provenance;
/// Named resource-pool backend configuration and endpoint validation.
pub mod resource_pool;

pub use postgres::postgres_connect_options;
#[cfg(test)]
pub(crate) use postgres::postgres_url_option_supported;

/// The configuration reference document (`README.md`), embedded so the admin
/// web UI can render per-field types, defaults, and descriptions for every
/// option in [`file::CarbideConfig`].
pub const CONFIG_REFERENCE_MD: &str = include_str!("README.md");
