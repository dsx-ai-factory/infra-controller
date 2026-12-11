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

use carbide_uuid::rack::RackGroupId;
use clap::Args;
use model::rack_type::RackCapabilityType;
use rpc::forge;
use serde::Deserialize;

#[derive(Args, Debug)]
pub(super) struct Attributes {
    /// Rack JSON; repeat for each rack. Example:
    /// {"rack_id":"rack-01","members":[{"type":"Switch","manufacturer":"NVIDIA","id":"switch-01","position":19}]}
    /// Both fields are required; use "members": [] for a rack without devices.
    /// Member type must be Compute, Switch, or PowerShelf. Omitting --rack supplies no racks.
    /// Member position is optional. Supply a rack-unit (U) integer from 0 to 4294967295 when known.
    #[arg(long = "rack", value_parser = parse_rack)]
    racks: Vec<RackInput>,
    /// Metadata name (ASCII, at most 256 characters). Defaults to empty.
    #[arg(long)]
    meta_name: Option<String>,
    /// Metadata description (at most 1024 bytes). Defaults to empty.
    #[arg(long)]
    meta_description: Option<String>,
    /// Metadata label as KEY:VALUE; repeat for each label. Omission supplies no labels.
    #[arg(long = "label")]
    labels: Vec<String>,
}

/// Rack input accepted by the CLI. Unlike the stored model, it rejects unknown
/// member keys so a misspelled `position` cannot silently clear a known value.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct RackInput {
    rack_id: carbide_uuid::rack::RackId,
    members: Vec<MemberInput>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct MemberInput {
    #[serde(default)]
    position: Option<u32>,
    #[serde(rename = "type")]
    device_type: RackCapabilityType,
    manufacturer: String,
    id: String,
}

fn parse_rack(value: &str) -> Result<RackInput, String> {
    serde_json::from_str(value).map_err(|e| format!("expected rack JSON {{rack_id, members}}: {e}"))
}

impl Attributes {
    pub(super) fn into_rpc(
        self,
        rack_group_id: RackGroupId,
        protocol: String,
        topology: String,
    ) -> forge::ExpectedRackGroup {
        ExpectedRackGroupJson {
            rack_group_id,
            protocol,
            topology,
            racks: self.racks,
            metadata: Some(forge::Metadata {
                name: self.meta_name.unwrap_or_default(),
                description: self.meta_description.unwrap_or_default(),
                labels: crate::metadata::parse_rpc_labels(self.labels),
            }),
        }
        .into()
    }
}

/// JSON import shape for `--format json expected-rack-group show` output.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ExpectedRackGroupJson {
    rack_group_id: RackGroupId,
    protocol: String,
    topology: String,
    #[serde(default)]
    racks: Vec<RackInput>,
    #[serde(default)]
    metadata: Option<forge::Metadata>,
}

impl From<ExpectedRackGroupJson> for forge::ExpectedRackGroup {
    fn from(value: ExpectedRackGroupJson) -> Self {
        Self {
            rack_group_id: Some(value.rack_group_id),
            protocol: value.protocol,
            topology: value.topology,
            racks: value
                .racks
                .into_iter()
                .map(|rack| forge::ExpectedRackGroupRack {
                    rack_id: Some(rack.rack_id),
                    members: rack
                        .members
                        .into_iter()
                        .map(|member| forge::ExpectedRackGroupMember {
                            position: member.position,
                            r#type: member.device_type.to_string(),
                            manufacturer: member.manufacturer,
                            id: member.id,
                        })
                        .collect(),
                })
                .collect(),
            metadata: value.metadata,
        }
    }
}
