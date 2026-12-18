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

use model::ib_fabric::PkeyRange;
use model::ib_partition::PartitionKey;

use crate as rpc;
use crate::errors::RpcDataConversionError;

impl TryFrom<rpc::forge::IbFabricPkeyRange> for PkeyRange {
    type Error = RpcDataConversionError;

    fn try_from(range: rpc::forge::IbFabricPkeyRange) -> Result<Self, Self::Error> {
        let pkey = |value: String| {
            PartitionKey::try_from(value)
                .map_err(|error| RpcDataConversionError::InvalidArgument(error.to_string()))
        };
        PkeyRange::new(pkey(range.first)?, pkey(range.last)?, range.auto_assign)
            .map_err(|error| RpcDataConversionError::InvalidArgument(error.to_string()))
    }
}

impl From<PkeyRange> for rpc::forge::IbFabricPkeyRange {
    fn from(range: PkeyRange) -> Self {
        Self {
            first: range.first().to_string(),
            last: range.last().to_string(),
            auto_assign: range.auto_assign(),
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;

    use super::*;

    #[test]
    fn parses_a_requested_pkey_range() {
        scenarios!(
            run = |(first, last): (&str, &str)| {
                PkeyRange::try_from(rpc::forge::IbFabricPkeyRange {
                    first: first.to_string(),
                    last: last.to_string(),
                    auto_assign: true,
                })
                .map(rpc::forge::IbFabricPkeyRange::from)
                .map(|range| (range.first, range.last, range.auto_assign))
                .map_err(drop)
            };
            "accepted bounds are reported in hexadecimal" {
                ("0x100", "0x3ff") => Yields(("0x100".to_string(), "0x3ff".to_string(), true)),
                ("256", "0X3FF") => Yields(("0x100".to_string(), "0x3ff".to_string(), true)),
                ("0x7ffe", "0x7ffe") => Yields(("0x7ffe".to_string(), "0x7ffe".to_string(), true)),
            }

            "rejected bounds" {
                ("", "0x3ff") => Fails,
                ("0x100", "0x8000") => Fails,
                ("0x100", "pkey") => Fails,
                ("0x200", "0x100") => Fails,
            }
        );
    }
}
