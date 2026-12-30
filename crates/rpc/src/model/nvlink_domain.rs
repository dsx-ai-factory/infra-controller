/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Wire validation for administrator-owned NVLink domain declarations.

use std::collections::HashSet;

use carbide_uuid::nvlink::NvLinkDomainId;
use model::nvlink_domain::{
    NvLinkDomain, NvLinkDomainMember, NvLinkDomainMemberType, NvLinkDomainRecord,
};
use uuid::Uuid;

use crate::errors::RpcDataConversionError;
use crate::model::expected_rack_group::validate_rack_group_id;
use crate::{common, forge};

/// Validates a Domain ID received in `common.UUID`. Domain IDs travel in that
/// message for wire compatibility, but the value is an opaque string such as a
/// rack group ID.
pub fn nvlink_domain_id(value: &common::Uuid) -> Result<NvLinkDomainId, RpcDataConversionError> {
    if value.value.trim().is_empty() || value.value.chars().count() > 128 {
        return Err(RpcDataConversionError::InvalidArgument(
            "id must contain 1 to 128 characters and not be blank".to_string(),
        ));
    }
    Ok(NvLinkDomainId::new(value.value.as_str()))
}

impl TryFrom<forge::CreateNvLinkDomainRequest> for NvLinkDomain {
    type Error = RpcDataConversionError;

    fn try_from(value: forge::CreateNvLinkDomainRequest) -> Result<Self, Self::Error> {
        let invalid = |message: &str| RpcDataConversionError::InvalidArgument(message.into());
        let rack_group_id = value
            .rack_group_id
            .ok_or(RpcDataConversionError::MissingArgument("rack_group_id"))?;
        validate_rack_group_id(&rack_group_id)?;
        if value
            .name
            .as_ref()
            .is_some_and(|name| name.trim().is_empty() || name.chars().count() > 256)
        {
            return Err(invalid("name must be nonblank and at most 256 characters"));
        }
        if value.members.is_empty() {
            return Err(invalid("members must not be empty"));
        }
        let mut unique = HashSet::new();
        let mut members = Vec::with_capacity(value.members.len());
        for value in value.members {
            let rack_index = value
                .rack_index
                .ok_or(RpcDataConversionError::MissingArgument("rack_index"))?;
            let slot_index = value
                .slot_index
                .ok_or(RpcDataConversionError::MissingArgument("slot_index"))?;
            let component_type: NvLinkDomainMemberType = value
                .component_type
                .parse()
                .map_err(|_| invalid("component_type must be Compute or Switch"))?;
            if !unique.insert((rack_index, slot_index, value.component_type)) {
                return Err(invalid("duplicate member position"));
            }
            members.push(NvLinkDomainMember {
                rack_index,
                slot_index,
                component_type,
            });
        }
        members.sort_by_key(|m| (m.rack_index, m.slot_index, m.component_type.as_str()));
        Ok(Self {
            id: NvLinkDomainId::new(Uuid::new_v4().to_string()),
            rack_group_id,
            name: value.name,
            members,
        })
    }
}

impl From<NvLinkDomain> for forge::NvLinkDomain {
    fn from(domain: NvLinkDomain) -> Self {
        Self {
            status: None,
            deleted: None,
            id: Some(domain.id.into()),
            rack_group_id: Some(domain.rack_group_id),
            name: domain.name,
            members: domain
                .members
                .into_iter()
                .map(|m| forge::NvLinkDomainMember {
                    rack_index: Some(m.rack_index),
                    slot_index: Some(m.slot_index),
                    component_type: m.component_type.to_string(),
                })
                .collect(),
        }
    }
}

impl From<NvLinkDomainRecord> for forge::NvLinkDomain {
    fn from(record: NvLinkDomainRecord) -> Self {
        let mut domain = Self::from(record.domain);
        domain.status = record
            .controller_state
            .zip(record.controller_state_version)
            .map(|(state, version)| forge::NvLinkDomainStatus {
                lifecycle: Some(forge::LifecycleStatus {
                    state: serde_json::to_string(&state).unwrap_or_default(),
                    version: version.version_string(),
                    state_reason: record.controller_state_outcome.map(Into::into),
                    sla: None,
                }),
                discovered_members: Vec::new(),
            });
        domain.deleted = record.deleted.map(Into::into);
        domain
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn declaration_validation() {
        let member = |rack, slot, kind: &str| forge::NvLinkDomainMember {
            rack_index: Some(rack),
            slot_index: Some(slot),
            component_type: kind.into(),
        };
        let request = forge::CreateNvLinkDomainRequest {
            rack_group_id: Some("group".parse().unwrap()),
            name: None,
            members: vec![
                member(1, 0, "Compute"),
                member(0, 1, "Compute"),
                member(0, 0, "Switch"),
                member(0, 0, "Compute"),
            ],
        };
        type Mutation = fn(&mut forge::CreateNvLinkDomainRequest);
        let cases: &[(&str, Mutation)] = &[
            ("missing group", |r| r.rack_group_id = None),
            ("empty membership", |r| r.members.clear()),
            ("missing rack index", |r| r.members[0].rack_index = None),
            ("missing slot index", |r| r.members[0].slot_index = None),
            ("invalid type", |r| {
                r.members[0].component_type = "switch".into()
            }),
            ("power shelf", |r| {
                r.members[0].component_type = "PowerShelf".into()
            }),
            ("duplicate position", |r| {
                r.members[0] = r.members[1].clone()
            }),
            ("blank name", |r| r.name = Some(" ".into())),
            ("long name", |r| r.name = Some("a".repeat(257))),
        ];
        for (name, mutate) in cases {
            let mut input = request.clone();
            mutate(&mut input);
            assert!(NvLinkDomain::try_from(input).is_err(), "{name}");
        }
        let domain = NvLinkDomain::try_from(request).unwrap();
        assert!(Uuid::parse_str(domain.id.as_str()).is_ok());
        assert_eq!(domain.name, None);
        let wire: forge::NvLinkDomain = domain.into();
        assert_eq!(
            wire.members,
            [
                member(0, 0, "Compute"),
                member(0, 0, "Switch"),
                member(0, 1, "Compute"),
                member(1, 0, "Compute"),
            ],
        );
    }
}
