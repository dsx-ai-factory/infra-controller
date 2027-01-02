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

use carbide_uuid::public_ip::PublicIpId;
use ipnetwork::IpNetwork;
use model::metadata::Metadata;
use model::public_ip::{
    NewPublicIp, PublicIp, PublicIpConfig, PublicIpSearchFilter, PublicIpState,
};

use crate::errors::RpcDataConversionError;
use crate::forge as rpc;

impl From<PublicIpState> for rpc::PublicIpState {
    fn from(value: PublicIpState) -> Self {
        match value {
            PublicIpState::Pending => Self::Pending,
            PublicIpState::Ready => Self::Ready,
            PublicIpState::Error => Self::Error,
            PublicIpState::Deleting => Self::Deleting,
        }
    }
}

impl TryFrom<rpc::PublicIpState> for PublicIpState {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::PublicIpState) -> Result<Self, RpcDataConversionError> {
        match value {
            rpc::PublicIpState::Pending => Ok(Self::Pending),
            rpc::PublicIpState::Ready => Ok(Self::Ready),
            rpc::PublicIpState::Error => Ok(Self::Error),
            rpc::PublicIpState::Deleting => Ok(Self::Deleting),
            rpc::PublicIpState::Unspecified => Err(RpcDataConversionError::InvalidValue(
                "PublicIpState".to_string(),
                value.as_str_name().to_string(),
            )),
        }
    }
}

impl From<PublicIp> for rpc::PublicIp {
    fn from(value: PublicIp) -> Self {
        let PublicIp {
            id,
            config,
            metadata,
            status,
            controller_state: _,
            state_version: _,
            deleted: _,
            version,
            created_at,
            updated_at,
        } = value;

        Self {
            id: Some(id),
            config: Some(rpc::PublicIpConfig {
                vpc_id: Some(config.vpc_id),
                address: config.address.to_string(),
                target_instance_id: config.target_instance_id,
                release_with_instance: config.release_with_instance,
            }),
            status: Some(rpc::PublicIpStatus {
                state: rpc::PublicIpState::from(status.state) as i32,
                message: status.message,
            }),
            metadata: Some(metadata.into()),
            version: version.version_string(),
            created_at: Some(created_at.into()),
            updated_at: Some(updated_at.into()),
        }
    }
}

impl TryFrom<rpc::PublicIpCreationRequest> for NewPublicIp {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::PublicIpCreationRequest) -> Result<Self, Self::Error> {
        let id = match value.id {
            Some(id) => id,
            None => PublicIpId::new(),
        };
        let vpc_id = value
            .vpc_id
            .ok_or(RpcDataConversionError::MissingArgument("vpc_id"))?;
        let address = IpNetwork::try_from(value.address.as_str())?;
        let metadata = value
            .metadata
            .map(TryInto::try_into)
            .transpose()?
            .unwrap_or_else(Metadata::new_with_default_name);

        let public_ip = Self {
            id,
            config: PublicIpConfig {
                vpc_id,
                address,
                target_instance_id: value.target_instance_id,
                release_with_instance: value.release_with_instance,
            },
            metadata,
        };
        public_ip.validate().map_err(|error| {
            RpcDataConversionError::InvalidArgument(format!("PublicIp is not valid: {error}"))
        })?;
        Ok(public_ip)
    }
}

impl TryFrom<rpc::PublicIpSearchFilter> for PublicIpSearchFilter {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::PublicIpSearchFilter) -> Result<Self, Self::Error> {
        let state = value
            .state
            .map(|raw| {
                rpc::PublicIpState::try_from(raw)
                    .map_err(|_| {
                        RpcDataConversionError::InvalidValue(
                            "PublicIpState".to_string(),
                            raw.to_string(),
                        )
                    })
                    .and_then(PublicIpState::try_from)
            })
            .transpose()?;

        Ok(Self {
            vpc_id: value.vpc_id,
            target_instance_id: value.target_instance_id,
            state,
        })
    }
}
