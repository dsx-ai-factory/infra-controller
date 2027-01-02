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
use model::gw_object::{GwObjectKind, GwObjectReport, GwObjectState};

use crate::errors::RpcDataConversionError;
use crate::forge as rpc;

impl TryFrom<&rpc::GwObjectStatus> for GwObjectReport {
    type Error = RpcDataConversionError;

    fn try_from(status: &rpc::GwObjectStatus) -> Result<Self, RpcDataConversionError> {
        let kind = match status.kind() {
            rpc::GwObjectKind::PublicIp => GwObjectKind::PublicIp,
            rpc::GwObjectKind::Unspecified => {
                return Err(RpcDataConversionError::InvalidValue(
                    "GwObjectKind".to_string(),
                    status.kind.to_string(),
                ));
            }
        };
        let object_id = status
            .id
            .parse()
            .map_err(|_| RpcDataConversionError::InvalidUuid("id", status.id.clone()))?;
        // An agent that cannot tell has not seen the rules staged.
        let state = match status.state() {
            rpc::GwObjectState::Ready => GwObjectState::Ready,
            rpc::GwObjectState::Error => GwObjectState::Error,
            rpc::GwObjectState::Pending | rpc::GwObjectState::Unspecified => GwObjectState::Pending,
        };
        Ok(Self {
            kind,
            object_id,
            state,
            message: status.message.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_status_needs_a_known_kind_and_an_id() {
        let status =
            |kind: rpc::GwObjectKind, id: &str, state: rpc::GwObjectState| rpc::GwObjectStatus {
                kind: kind.into(),
                id: id.to_string(),
                state: state.into(),
                message: "staged".to_string(),
            };
        let id = "4f8a7d21-0c3e-4b9a-a6f1-2d7e5c9b0a33";

        let report = GwObjectReport::try_from(&status(
            rpc::GwObjectKind::PublicIp,
            id,
            rpc::GwObjectState::Ready,
        ))
        .unwrap();
        assert_eq!(report.kind, GwObjectKind::PublicIp);
        assert_eq!(report.object_id.to_string(), id);
        assert_eq!(report.state, GwObjectState::Ready);
        assert_eq!(report.message, "staged");

        let unknown_state = GwObjectReport::try_from(&status(
            rpc::GwObjectKind::PublicIp,
            id,
            rpc::GwObjectState::Unspecified,
        ))
        .unwrap();
        assert_eq!(unknown_state.state, GwObjectState::Pending);

        assert!(
            GwObjectReport::try_from(&status(
                rpc::GwObjectKind::Unspecified,
                id,
                rpc::GwObjectState::Ready,
            ))
            .is_err()
        );
        assert!(
            GwObjectReport::try_from(&status(
                rpc::GwObjectKind::PublicIp,
                "not-a-uuid",
                rpc::GwObjectState::Ready,
            ))
            .is_err()
        );
    }
}
