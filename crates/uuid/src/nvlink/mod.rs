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

use std::fmt::{self, Debug, Display, Formatter};
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use crate::typed_uuids::{TypedUuid, UuidSubtype};

/// Marker type for NvLinkPartitionId
pub struct NvLinkPartitionIdMarker;

impl UuidSubtype for NvLinkPartitionIdMarker {
    const TYPE_NAME: &'static str = "NvLinkPartitionId";
}

/// NvLinkPartitionId is a strongly typed UUID specific to an NvLink partition.
pub type NvLinkPartitionId = TypedUuid<NvLinkPartitionIdMarker>;

/// Marker type for NvLinkLogicalPartitionId
pub struct NvLinkLogicalPartitionIdMarker;

impl UuidSubtype for NvLinkLogicalPartitionIdMarker {
    const TYPE_NAME: &'static str = "NvLinkLogicalPartitionId";
}

/// NvLinkLogicalPartitionId is a strongly typed UUID for NvLink logical partitions.
pub type NvLinkLogicalPartitionId = TypedUuid<NvLinkLogicalPartitionIdMarker>;

/// Marker type for NvLinkFabricId
pub struct NvLinkFabricIdMarker;

impl UuidSubtype for NvLinkFabricIdMarker {
    const TYPE_NAME: &'static str = "NvLinkFabricId";
}

/// NvLinkFabricId is the NVLink fabric domain UUID that NMX-C reports for a
/// switch tray, as opposed to a Core NVLink Domain declaration.
pub type NvLinkFabricId = TypedUuid<NvLinkFabricIdMarker>;

/// Identifies a Core NVLink Domain declaration.
///
/// A Domain that Core creates for a rack group uses the rack group ID; an
/// operator-declared Domain uses the ID it was created with. Only [`FromStr`]
/// rejects an empty ID; API input goes through it.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[serde(transparent)]
#[cfg_attr(feature = "sqlx", sqlx(transparent))]
pub struct NvLinkDomainId(String);

impl NvLinkDomainId {
    /// Wraps `id` without validating it.
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    /// The ID text.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Debug for NvLinkDomainId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        Display::fmt(self, f)
    }
}

impl Display for NvLinkDomainId {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for NvLinkDomainId {
    type Err = NvLinkDomainIdParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        if s.is_empty() {
            return Err(NvLinkDomainIdParseError::Empty);
        }
        Ok(Self(s.to_string()))
    }
}

impl From<&str> for NvLinkDomainId {
    fn from(s: &str) -> Self {
        Self(s.to_string())
    }
}

impl From<String> for NvLinkDomainId {
    fn from(s: String) -> Self {
        Self(s)
    }
}

impl From<NvLinkDomainId> for String {
    fn from(id: NvLinkDomainId) -> Self {
        id.0
    }
}

impl AsRef<str> for NvLinkDomainId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Why text is not a valid [`NvLinkDomainId`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum NvLinkDomainIdParseError {
    #[error("NvLinkDomainId cannot be empty")]
    Empty,
}

#[cfg(test)]
mod nvlink_partition_id_tests {
    use super::*;
    use crate::typed_uuid_tests;
    typed_uuid_tests!(NvLinkPartitionId, "NvLinkPartitionId", "id");
}

#[cfg(test)]
mod nvlink_logical_partition_id_tests {
    use super::*;
    use crate::typed_uuid_tests;
    typed_uuid_tests!(NvLinkLogicalPartitionId, "NvLinkLogicalPartitionId", "id");
}

#[cfg(test)]
mod nvlink_fabric_id_tests {
    use super::*;
    use crate::typed_uuid_tests;
    typed_uuid_tests!(NvLinkFabricId, "NvLinkFabricId", "id");
}

#[cfg(test)]
mod nvlink_domain_id_tests {
    use super::*;

    #[test]
    fn parses_and_renders_as_bare_text() {
        for (input, expected) in [
            ("", Err(NvLinkDomainIdParseError::Empty)),
            ("rack-group-a", Ok("rack-group-a")),
        ] {
            let parsed = input.parse::<NvLinkDomainId>();
            assert_eq!(
                parsed.as_ref().map(NvLinkDomainId::as_str),
                expected.as_deref(),
                "{input:?}"
            );
            let Ok(id) = parsed else { continue };
            assert_eq!(id.to_string(), input);
            assert_eq!(format!("{id:?}"), input);
            let json = serde_json::to_string(&id).unwrap();
            assert_eq!(json, format!("\"{input}\""));
            assert_eq!(serde_json::from_str::<NvLinkDomainId>(&json).unwrap(), id);
        }
    }
}
