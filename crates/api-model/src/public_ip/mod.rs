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

//! Tenant public IP reservations.
//!
//! A `PublicIp` reserves one externally routable host address on a VPC and,
//! once attached to one private address of an instance, carries a 1:1
//! translation to it. Core owns the object and its lifecycle; the datapath
//! that realizes the translation is provided by the configured network backend.

use std::collections::HashMap;
use std::net::IpAddr;

use carbide_uuid::instance::InstanceId;
use carbide_uuid::public_ip::PublicIpId;
use carbide_uuid::vpc::VpcId;
use chrono::{DateTime, Utc};
use config_version::ConfigVersion;
use ipnetwork::IpNetwork;
use serde::{Deserialize, Serialize};
use sqlx::postgres::PgRow;
use sqlx::{FromRow, Row};

use crate::ConfigValidationError;
use crate::metadata::Metadata;

/// Propagation state of a public IP reservation.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize, sqlx::Type)]
#[sqlx(type_name = "public_ip_state")]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PublicIpState {
    /// Reserved in Core, not yet realized on the datapath.
    Pending,
    /// Realized: the translation is active on the terminating device.
    Ready,
    /// The reservation could not be realized.
    Error,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicIpConfig {
    /// VPC that owns the reservation.
    pub vpc_id: VpcId,
    /// The externally routable address, as a single host prefix (/32 or /128).
    pub address: IpNetwork,
    /// The private address that receives the 1:1 translation, if attached.
    pub target: Option<PublicIpTarget>,
}

/// One private address on one interface of an instance.
///
/// An instance can have interfaces in several VPCs, each with its own address,
/// so a public IP points at the address and not at the instance as a whole.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicIpTarget {
    pub instance_id: InstanceId,
    pub private_address: IpAddr,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublicIpStatus {
    pub state: PublicIpState,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicIp {
    pub id: PublicIpId,
    pub config: PublicIpConfig,
    pub metadata: Metadata,
    pub status: PublicIpStatus,
    pub version: ConfigVersion,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// A public IP before it is persisted. Core sets the initial state.
#[derive(Clone, Debug)]
pub struct NewPublicIp {
    pub id: PublicIpId,
    pub config: PublicIpConfig,
    pub metadata: Metadata,
}

impl NewPublicIp {
    pub fn validate(&self) -> Result<(), ConfigValidationError> {
        let address = self.config.address;
        let host_len = match address {
            IpNetwork::V4(_) => 32,
            IpNetwork::V6(_) => 128,
        };
        if address.prefix() != host_len {
            return Err(ConfigValidationError::invalid_value(format!(
                "public IP address {address} must be a single host address (/{host_len})"
            )));
        }
        if address.ip() != address.network() {
            return Err(ConfigValidationError::invalid_value(format!(
                "public IP address {address} is not in canonical form"
            )));
        }
        if let Some(target) = self.config.target
            && target.private_address.is_ipv4() != address.is_ipv4()
        {
            return Err(ConfigValidationError::invalid_value(format!(
                "public IP address {address} and private address {} are different address families",
                target.private_address
            )));
        }
        self.metadata.validate(true)
    }
}

/// Fields a caller may filter a public IP search by.
#[derive(Clone, Debug, Default)]
pub struct PublicIpSearchFilter {
    pub vpc_id: Option<VpcId>,
    pub target_instance_id: Option<InstanceId>,
    pub state: Option<PublicIpState>,
}

impl<'r> FromRow<'r, PgRow> for PublicIp {
    fn from_row(row: &'r PgRow) -> Result<Self, sqlx::Error> {
        let labels: sqlx::types::Json<HashMap<String, String>> = row.try_get("labels")?;

        Ok(Self {
            id: row.try_get("id")?,
            config: PublicIpConfig {
                vpc_id: row.try_get("vpc_id")?,
                address: row.try_get("address")?,
                target: target_from_columns(
                    row.try_get("target_instance_id")?,
                    row.try_get("target_private_address")?,
                )?,
            },
            metadata: Metadata {
                name: row.try_get("name")?,
                description: row.try_get("description")?,
                labels: labels.0,
            },
            status: PublicIpStatus {
                state: row.try_get("state")?,
            },
            version: row.try_get("version")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}

// The table keeps both target columns set or both null (public_ips_target_complete).
fn target_from_columns(
    instance_id: Option<InstanceId>,
    private_address: Option<IpAddr>,
) -> Result<Option<PublicIpTarget>, sqlx::Error> {
    match (instance_id, private_address) {
        (Some(instance_id), Some(private_address)) => Ok(Some(PublicIpTarget {
            instance_id,
            private_address,
        })),
        (None, None) => Ok(None),
        _ => Err(sqlx::Error::ColumnDecode {
            index: "target_private_address".to_string(),
            source: "public IP target is only partly set".into(),
        }),
    }
}
