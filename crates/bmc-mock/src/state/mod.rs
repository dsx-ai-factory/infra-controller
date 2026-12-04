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

//! State and transitions of the simulated devices.

pub(crate) mod accounts;
pub(crate) mod bios;
pub(crate) mod bluefield;
pub(crate) mod boot;
pub(crate) mod event_log;
pub(crate) mod idrac;
pub(crate) mod ilo;
pub(crate) mod manager;
pub(crate) mod oem;
pub(crate) mod supermicro;
pub(crate) mod system;
pub(crate) mod update;
pub(crate) mod virtual_media;
