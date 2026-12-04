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

use std::sync::Arc;

use super::bluefield::BluefieldState;
use super::idrac::IdracState;
use super::supermicro::SupermicroState;

#[derive(Clone)]
pub(crate) enum OemState {
    NvidiaBluefield(Arc<BluefieldState>),
    DellIdrac(Arc<IdracState>),
    Supermicro(Arc<SupermicroState>),
    Other,
}

impl OemState {
    pub(crate) fn on_power_on(&self) {
        match self {
            Self::NvidiaBluefield(bluefield) => bluefield.on_power_on(),
            Self::DellIdrac(idrac) => idrac.jobs.on_power_on(),
            Self::Supermicro(_) | Self::Other => {}
        }
    }

    pub(crate) fn reset_to_defaults(&self) {
        match self {
            Self::DellIdrac(idrac) => idrac.reset_attributes(),
            Self::Supermicro(supermicro) => supermicro.reset_to_defaults(),
            Self::NvidiaBluefield(_) | Self::Other => {}
        }
    }
}
