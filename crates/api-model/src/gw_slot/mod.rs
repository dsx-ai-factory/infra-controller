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
//! GW slot assignments.
//!
//! A GW DPU has slots the operator provisions once, each a sub-interface of
//! an uplink with a matching sub-interface on the border. A VPC with a public
//! IP holds one internet slot on every GW DPU of its GW group, and the
//! GW DPUs render the VPC's routing instance on it. The slot's addresses
//! stay in site configuration; the assignment records the uplink and VLAN,
//! and the VLAN Core fixed for the VPC's L3 VNI on that GW DPU.

use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

#[derive(Clone, Copy, Debug, Eq, PartialEq, sqlx::Type)]
#[sqlx(type_name = "gw_slot_kind", rename_all = "snake_case")]
pub enum GwSlotKind {
    Internet,
}

/// One slot of one GW DPU, held by a VPC.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct GwSlotAssignment {
    pub gw_dpu_machine_id: DpuMachineId,
    pub kind: GwSlotKind,
    pub uplink: String,
    pub vlan_id: u16,
    /// The GW group the slot was taken in, which is the VPC's group.
    pub gw_group: String,
    pub vpc_id: VpcId,
    /// The VLAN of the VPC's L3 VNI on this GW DPU, shared by every
    /// assignment of the VPC there.
    pub l3vni_vlan: u16,
}

impl<'r> FromRow<'r, PgRow> for GwSlotAssignment {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let vlan_id: i32 = row.try_get("vlan_id")?;
        let vlan_id = u16::try_from(vlan_id).map_err(|error| sqlx::Error::ColumnDecode {
            index: "vlan_id".to_string(),
            source: Box::new(error),
        })?;
        let l3vni_vlan: i32 = row.try_get("l3vni_vlan")?;
        let l3vni_vlan = u16::try_from(l3vni_vlan).map_err(|error| sqlx::Error::ColumnDecode {
            index: "l3vni_vlan".to_string(),
            source: Box::new(error),
        })?;
        Ok(Self {
            gw_dpu_machine_id: row.try_get("gw_dpu_machine_id")?,
            kind: row.try_get("kind")?,
            uplink: row.try_get("uplink")?,
            vlan_id,
            gw_group: row.try_get("gw_group")?,
            vpc_id: row.try_get("vpc_id")?,
            l3vni_vlan,
        })
    }
}
