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

//! Contracts and resource interpretation shared by BMC drivers and exploration.
//!
//! A capability whose operations have a spec-compliant Redfish form defaults
//! every operation to the driver named by its `standard` method, so a vendor
//! or model driver implements only its deviations. The standard behavior
//! itself lives with the drivers.
//! Shared boot-option predicates and persistent-order reads let drivers and
//! exploration identify the same firmware entry; mutation policy stays in drivers.
//!
//! This crate intentionally contains no transport implementation, credentials,
//! endpoint origins, or API-model types.

mod capabilities;
mod error;
mod identity;
mod matcher;
mod operation;
mod quirk;
mod selection;
mod transport;

pub use capabilities::{
    Accounts, Attestation, Bios, BiosDiff, BiosSettings, BiosStatus, BmcControl, BootController,
    BootInterfaceSelector, BootOrder, BootOrderEntry, BootOrderStatus, BootProgress,
    BootProgressTypes, Console, ConsoleFallback, ConsoleSpec, ConsoleSpecError, ConsoleState,
    ConsoleStatus, CurrentBootOrder, Dpu, DpuStatus, EscapeSeq, EvidenceProgress, Firmware,
    FirmwareComponent, FirmwareFile, FirmwareUpload, HostPrivilegeLevel, HpeBootOrder, ImageUpdate,
    Lockdown, LockdownDesiredState, LockdownScope, LockdownState, LockdownStatus, ManagerSettings,
    ManagerSettingsDiff, ManagerSettingsStatus, NicMode, NonEmptyBytes, NonEmptyBytesError,
    OemBootOrder, Power, RshimState, SecureBoot, SecureBootStatus, SshShellSpec, Storage, SuperNic,
    TimeStatus, gbx00_http_boot_option_matches,
    gbx00_ordered_boot_options, hpe_http_boot_option_matches, matches_http_ipv4_device_path,
};
pub use error::{AuthError, PlatformError, UnreachableCause};
pub use identity::{
    ChassisIdentity, FirmwareInventoryIdentity, ManagerIdentity, PlatformIdentity,
    ServiceRootIdentity, SystemIdentity,
};
pub use matcher::{
    FirmwareVersionRange, FirmwareVersionRangeError, IdentityField, IdentityMatcher, MatchPattern,
    Precedence, derived_precedence,
};
/// The Redfish power types the [`Power`] capability reads and requests.
pub use nv_redfish::resource::{PowerState, ResetType};
/// The firmware inventory entry the [`Firmware`] capability reads.
pub use nv_redfish::schema::software_inventory::SoftwareInventory;
/// Standard Redfish Task schema types returned by task inspection operations.
pub use nv_redfish::schema::task::{Task, TaskState};
pub use operation::{
    Cancellation, DriverOutcome, OperationReference, OperationStatus, VendorJobId, VendorJobIdError,
};
pub use quirk::Quirk;
pub use selection::Capability;
pub use transport::{ClassifyBmcError, Fetched, IpmiOps, OpCx};
