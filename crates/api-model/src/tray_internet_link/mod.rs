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

//! Tray internet links.
//!
//! The DPU of an instance translates that instance's public IPs itself, on a
//! VLAN sub-interface of its uplink toward the leaf. A DPU has one link per VPC
//! in which its instance has a public IP. Each link has a VLAN from the site's
//! list and a /31 from the site's link pool.

use std::net::Ipv4Addr;

use carbide_uuid::instance::InstanceId;
use carbide_uuid::machine::DpuMachineId;
use carbide_uuid::vpc::VpcId;
use ipnetwork::{IpNetwork, Ipv4Network};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

/// One DPU's internet link for one VPC of its instance.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TrayInternetLink {
    pub dpu_machine_id: DpuMachineId,
    pub vpc_id: VpcId,
    /// The instance whose public IPs the link carries.
    pub instance_id: InstanceId,
    pub vlan_id: u16,
    /// The link's /31.
    pub link_prefix: Ipv4Network,
}

impl TrayInternetLink {
    /// The leaf's side of the link, which is the DPU's BGP peer. The leaf
    /// takes the even address so the leaf configuration can be written from
    /// the pool alone.
    pub fn leaf_address(&self) -> Ipv4Addr {
        self.link_prefix.network()
    }

    /// The DPU's side of the link, the odd address.
    pub fn dpu_address(&self) -> Ipv4Addr {
        Ipv4Addr::from(u32::from(self.link_prefix.network()) | 1)
    }
}

impl<'r> FromRow<'r, PgRow> for TrayInternetLink {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let decode = |index: &str, source: Box<dyn std::error::Error + Send + Sync>| {
            sqlx::Error::ColumnDecode {
                index: index.to_string(),
                source,
            }
        };
        let vlan_id: i32 = row.try_get("vlan_id")?;
        let vlan_id = u16::try_from(vlan_id).map_err(|error| decode("vlan_id", Box::new(error)))?;
        let link_prefix = match row.try_get::<IpNetwork, _>("link_prefix")? {
            IpNetwork::V4(prefix) if prefix.prefix() == 31 => prefix,
            other => {
                return Err(decode(
                    "link_prefix",
                    format!("{other} is not an IPv4 /31").into(),
                ));
            }
        };
        Ok(Self {
            dpu_machine_id: row.try_get("dpu_machine_id")?,
            vpc_id: row.try_get("vpc_id")?,
            instance_id: row.try_get("instance_id")?,
            vlan_id,
            link_prefix,
        })
    }
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};

    use super::*;

    #[test]
    fn leaf_takes_the_even_address_and_the_dpu_the_odd_one() {
        let dpu_machine_id: DpuMachineId = MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [0x11; 32],
            MachineType::Dpu,
        )
        .try_into()
        .unwrap();
        let link = TrayInternetLink {
            dpu_machine_id,
            vpc_id: VpcId::new(),
            instance_id: InstanceId::new(),
            vlan_id: 2994,
            link_prefix: "198.51.100.6/31".parse().unwrap(),
        };
        assert_eq!(link.leaf_address(), Ipv4Addr::new(198, 51, 100, 6));
        assert_eq!(link.dpu_address(), Ipv4Addr::new(198, 51, 100, 7));
    }
}
