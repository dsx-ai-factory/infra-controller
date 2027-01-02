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

//! Public IPs: one public address reserved in one VPC. With a target instance it translates 1:1
//! to the instance's address in the VPC. Without one it is a reservation.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr};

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
use crate::controller_outcome::PersistentStateHandlerOutcome;
use crate::metadata::Metadata;

/// The IPv4 dummy address of RFC 7600. GW DPUs route NAT gateway addresses through it, so no
/// public IP may take it.
pub const NAT_ANCHOR: Ipv4Addr = Ipv4Addr::new(192, 0, 0, 8);

#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize, sqlx::Type)]
#[sqlx(type_name = "public_ip_state")]
#[sqlx(rename_all = "snake_case")]
#[serde(rename_all = "snake_case", tag = "state")]
pub enum PublicIpState {
    /// Not yet staged on every DPU that renders it, or not attached to an instance.
    Pending,
    /// Every DPU that renders it reported its rules staged.
    Ready,
    /// A DPU that renders it reported that HBN refused its rules.
    Error,
    /// Deleted. The row stays until every DPU that rendered it dropped the address.
    Deleting,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicIpConfig {
    /// VPC that owns the reservation.
    pub vpc_id: VpcId,
    /// The externally routable address, as a single host prefix (/32 or /128).
    pub address: IpNetwork,
    /// Instance that receives the 1:1 translation, if attached.
    pub target_instance_id: Option<InstanceId>,
    /// The public IP is deleted with its target instance.
    pub release_with_instance: bool,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicIpStatus {
    pub state: PublicIpState,
    /// Why the public IP is not ready, or what it waits for.
    pub message: String,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublicIp {
    pub id: PublicIpId,
    pub config: PublicIpConfig,
    pub metadata: Metadata,
    /// What the tenant reads: `deleting` from the delete request on.
    pub status: PublicIpStatus,
    /// The state only the controller writes. It reaches `deleting` on the controller's pass after
    /// the delete request.
    pub controller_state: PublicIpState,
    /// When the controller last moved `controller_state`. The object's `version` does not move
    /// with it.
    pub state_version: ConfigVersion,
    /// When the public IP was deleted. The row stays until every DPU that rendered it dropped it.
    pub deleted: Option<DateTime<Utc>>,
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
        if address.ip() == IpAddr::V4(NAT_ANCHOR) {
            return Err(ConfigValidationError::invalid_value(format!(
                "address {NAT_ANCHOR} is reserved for NAT gateway routing"
            )));
        }
        if self.config.release_with_instance && self.config.target_instance_id.is_none() {
            return Err(ConfigValidationError::invalid_value(
                "a public IP released with its instance needs a target instance".to_string(),
            ));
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
        let config = PublicIpConfig {
            vpc_id: row.try_get("vpc_id")?,
            address: row.try_get("address")?,
            target_instance_id: row.try_get("target_instance_id")?,
            release_with_instance: row.try_get("release_with_instance")?,
        };
        let controller_state: PublicIpState = row.try_get("state")?;
        let deleted: Option<DateTime<Utc>> = row.try_get("deleted")?;
        let state = match deleted {
            Some(_) => PublicIpState::Deleting,
            None => controller_state,
        };
        let outcome: Option<sqlx::types::Json<PersistentStateHandlerOutcome>> =
            row.try_get("controller_state_outcome")?;
        // The controller's last pass says why the public IP waits. Before its first pass only
        // what the row itself shows is known, and a pass from before the delete says nothing
        // about it.
        let message = match outcome.map(|outcome| outcome.0) {
            _ if deleted.is_some() && controller_state != PublicIpState::Deleting => String::new(),
            Some(PersistentStateHandlerOutcome::Wait { reason, .. }) => reason,
            Some(PersistentStateHandlerOutcome::Error { err, .. }) => err,
            Some(_) => String::new(),
            None => match (state, config.target_instance_id, config.address) {
                (PublicIpState::Pending, None, _) => "not attached to an instance",
                (PublicIpState::Pending, Some(_), IpNetwork::V6(_)) => {
                    "only IPv4 public IPs are rendered"
                }
                _ => "",
            }
            .to_string(),
        };

        Ok(Self {
            id: row.try_get("id")?,
            config,
            metadata: Metadata {
                name: row.try_get("name")?,
                description: row.try_get("description")?,
                labels: labels.0,
            },
            status: PublicIpStatus { state, message },
            controller_state,
            state_version: row.try_get("controller_state_version")?,
            deleted,
            version: row.try_get("version")?,
            created_at: row.try_get("created_at")?,
            updated_at: row.try_get("updated_at")?,
        })
    }
}
