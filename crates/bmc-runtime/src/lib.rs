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

//! Runtime-owned BMC endpoint wiring over a resolved driver selection, the
//! platform identity that selection matches on, projected from a stored
//! exploration report, and the status of asynchronous work drivers hand back.

mod capabilities;
mod connection;
mod credentials;
mod endpoint;
mod error;
mod identity;
mod ipmi;
mod observe;
mod status;
#[cfg(test)]
mod test_support;

pub use capabilities::BoundDriver;
pub use connection::{AuthRetryError, ConnectionManager, DriverConnector, DriverPools, ipmi_port};
pub use credentials::{
    CredentialLease, CredentialRequest, CredentialRequestError, RuntimeAuthMode,
    RuntimeCredentialProvider, StoredRootCredentials,
};
pub use endpoint::{BmcRef, BmcRefError, ConnectedBmc, ExploredBmcRefError, console_spec};
pub use error::{
    ConnectError, DriverConnectorError, ExploredConnectError, ExploredConsoleSpecError,
};
pub use identity::platform_identity;
pub use ipmi::EndpointIpmiOps;
