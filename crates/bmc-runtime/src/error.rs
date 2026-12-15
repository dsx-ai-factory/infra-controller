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

use bmc_drivers::{CatalogError, SelectError};
use bmc_platform::PlatformError;
use thiserror::Error;

use crate::{CredentialRequestError, ExploredBmcRefError};

/// Failure while authenticating and connecting to a BMC.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ConnectError {
    /// Credential acquisition or refresh failed.
    #[error("BMC credential provider failed: {0}")]
    Credentials(PlatformError),
    /// Concrete Redfish transport or authentication failed.
    #[error("BMC connection failed: {0}")]
    Transport(PlatformError),
}

/// A [`crate::DriverConnector`] that could not be built.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum DriverConnectorError {
    #[error(transparent)]
    CallerIdentity(#[from] CredentialRequestError),
    /// The pool for explicit credentials routes through nico-bmc-proxy,
    /// which authenticates with the stored credentials instead.
    #[error("the direct BMC pool must not route through nico-bmc-proxy")]
    ProxiedDirectPool,
}

/// Failure to connect to a BMC from its exploration report.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ExploredConnectError {
    #[error(transparent)]
    Reference(#[from] ExploredBmcRefError),
    #[error(transparent)]
    Connect(#[from] ConnectError),
}

impl ExploredConnectError {
    /// Classifies this connection failure as a [`PlatformError`] so callers can
    /// branch on authentication or transport failures uniformly.
    pub fn into_platform_error(self) -> PlatformError {
        match self {
            Self::Connect(ConnectError::Transport(err) | ConnectError::Credentials(err)) => err,
            Self::Reference(err) => PlatformError::InvalidResponse {
                message: err.to_string(),
            },
        }
    }
}

/// Failure to resolve a BMC's console transport from its exploration report.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ExploredConsoleSpecError {
    /// Exploration has not recorded the service root drivers select by.
    #[error("BMC has no drivers selected until site exploration records its service root")]
    NoServiceRoot,
    #[error(transparent)]
    Select(#[from] SelectError),
    #[error(transparent)]
    Catalog(#[from] CatalogError),
    #[error(transparent)]
    Platform(#[from] PlatformError),
}
