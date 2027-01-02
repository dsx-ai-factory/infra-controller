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
//! What a DPU reports about the GW objects it renders.
//!
//! A GW DPU renders the public IPs of the VPCs in its gw_vpcs, and a tray DPU those on its
//! internet links. With each status report the agent names the GW config version it applied and
//! one status per object. Core keeps the DPU's last report that matches the version it would
//! send now.

use carbide_uuid::machine::DpuMachineId;
use chrono::{DateTime, Utc};
use uuid::Uuid;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq, sqlx::Type)]
#[sqlx(type_name = "gw_object_kind", rename_all = "snake_case")]
pub enum GwObjectKind {
    PublicIp,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "gw_object_state", rename_all = "snake_case")]
pub enum GwObjectState {
    /// Rendered; HBN has not reported staging its NAT rules yet.
    Pending,
    /// HBN staged its NAT rules.
    Ready,
    /// HBN refused its NAT rules.
    Error,
}

/// One object's status in a DPU's report.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GwObjectReport {
    pub kind: GwObjectKind,
    pub object_id: Uuid,
    pub state: GwObjectState,
    /// HBN's error, or why the state is not known.
    pub message: String,
}

/// A stored status of one object, from the DPU's last stored report.
#[derive(Clone, Debug, Eq, PartialEq, sqlx::FromRow)]
pub struct StoredGwObjectReport {
    pub dpu_machine_id: DpuMachineId,
    pub state: GwObjectState,
    pub message: String,
    /// When the DPU's last stored report arrived.
    pub reported_at: DateTime<Utc>,
}
