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

/// FirmwareBaselineId identifies a firmware baseline as `{product}_{milestone}`.
#[derive(Clone, Debug, PartialEq, Eq)]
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
