/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::fmt;

use prost::DecodeError;
use prost::bytes::{Buf, BufMut};
use prost::encoding::{DecodeContext, WireType};

/// FirmwareBaselineId identifies a firmware baseline as `{product}_{milestone}`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
#[cfg_attr(feature = "sqlx", derive(sqlx::Type))]
#[cfg_attr(feature = "sqlx", sqlx(transparent))]
pub struct FirmwareBaselineId(String);

impl FirmwareBaselineId {
    /// The ID of the baseline for `product` and `milestone`.
    pub fn new(product: &str, milestone: &str) -> Self {
        Self(format!("{product}_{milestone}"))
    }

    /// The ID as a string.
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for FirmwareBaselineId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl prost::Message for FirmwareBaselineId {
    fn encode_raw(&self, buf: &mut impl BufMut)
    where
        Self: Sized,
    {
        if !self.0.is_empty() {
            prost::encoding::string::encode(1, &self.0, buf);
        }
    }

    fn merge_field(
        &mut self,
        tag: u32,
        wire_type: WireType,
        buf: &mut impl Buf,
        ctx: DecodeContext,
    ) -> Result<(), DecodeError>
    where
        Self: Sized,
    {
        let mut msg = rpc::FirmwareBaselineId { id: self.0.clone() };
        msg.merge_field(tag, wire_type, buf, ctx)?;
        self.0 = msg.id;
        Ok(())
    }

    fn encoded_len(&self) -> usize {
        crate::string_field_len(self.0.len())
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

mod rpc {
    #[derive(prost::Message)]
    pub(super) struct FirmwareBaselineId {
        #[prost(string, tag = "1")]
        pub(super) id: String,
    }
}
