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

use model::resource_pool::define::{
    Range, RangeBoundError, ResourcePoolConfig, ResourcePoolDef, ResourcePoolType,
};
use model::resource_pool::{ResourcePoolSnapshot, ResourcePoolStats};

use crate as rpc;

impl From<ResourcePoolType> for rpc::forge::ResourcePoolType {
    fn from(pool_type: ResourcePoolType) -> Self {
        match pool_type {
            ResourcePoolType::Integer => Self::Integer,
            ResourcePoolType::Ipv4 => Self::Ipv4,
            ResourcePoolType::Ipv6 => Self::Ipv6,
            ResourcePoolType::Ipv6Prefix => Self::Ipv6Prefix,
        }
    }
}

impl rpc::forge::SiteConfigRange {
    /// Reports the declared ranges of a pool of `pool_type` by the first and
    /// last value each covers.
    ///
    /// A range that covers no value is left out.
    pub fn from_declared(
        ranges: Vec<Range>,
        pool_type: ResourcePoolType,
    ) -> Result<Vec<Self>, RangeBoundError> {
        ranges
            .into_iter()
            .filter_map(|range| {
                range
                    .inclusive_bounds(pool_type)
                    .map(|bounds| {
                        bounds.map(|(first, last)| Self {
                            first,
                            last,
                            auto_assign: range.auto_assign,
                        })
                    })
                    .transpose()
            })
            .collect()
    }
}

impl TryFrom<(String, ResourcePoolConfig)> for rpc::forge::SiteConfigPool {
    type Error = RangeBoundError;

    fn try_from((name, pool): (String, ResourcePoolConfig)) -> Result<Self, Self::Error> {
        let ResourcePoolDef {
            ranges,
            prefix,
            pool_type,
            delegate_prefix_len,
        } = pool.definition;
        Ok(Self {
            name,
            r#type: rpc::forge::ResourcePoolType::from(pool_type) as i32,
            ranges: rpc::forge::SiteConfigRange::from_declared(ranges, pool_type)?,
            prefix,
            delegate_prefix_len: delegate_prefix_len.map(u32::from),
            backend: pool.backend,
            remote_pool: pool.remote_pool,
        })
    }
}

impl From<ResourcePoolStats> for rpc::forge::ResourcePoolStats {
    fn from(stats: ResourcePoolStats) -> Self {
        Self {
            used: stats.used as u64,
            free: stats.free as u64,
            auto_assign_used: stats.auto_assign_used as u64,
            auto_assign_free: stats.auto_assign_free as u64,
            non_auto_assign_used: stats.non_auto_assign_used as u64,
            non_auto_assign_free: stats.non_auto_assign_free as u64,
        }
    }
}

impl From<ResourcePoolSnapshot> for rpc::forge::ResourcePool {
    fn from(rp: ResourcePoolSnapshot) -> Self {
        rpc::forge::ResourcePool {
            name: rp.name,
            min: rp.min,
            max: rp.max,
            total: (rp.stats.free + rp.stats.used) as u64,
            allocated: rp.stats.used as u64,
        }
    }
}
