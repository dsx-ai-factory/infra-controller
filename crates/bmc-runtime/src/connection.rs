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

use std::net::SocketAddr;
use std::sync::Arc;

use bmc_drivers::Rules;
use bmc_platform::{
    AuthError, ChassisIdentity, ConsoleSpec, IpmiOps, PlatformError, PlatformIdentity,
    ServiceRootIdentity,
};
use carbide_ipmi::IPMITool;
use carbide_redfish::nv_redfish::{NvRedfishClientPool, NvRedfishConnection, RedfishBmc};
use carbide_secrets::credentials::{CredentialReader, Credentials};
use carbide_utils::redfish::{BmcAccessInfo, parse_uri_host_ip};
use model::site_explorer::EndpointExplorationReport;
use nv_redfish::bmc_http::BmcCredentials;
use thiserror::Error;

use crate::credentials::ProxyAuthenticated;
use crate::observe::observe;
use crate::{
    BmcRef, BmcRefError, ConnectError, ConnectedBmc, CredentialRequest, CredentialRequestError,
    DriverConnectorError, EndpointIpmiOps, ExploredBmcRefError, ExploredConnectError,
    ExploredConsoleSpecError, RuntimeAuthMode, RuntimeCredentialProvider, StoredRootCredentials,
};

/// Constructs and refreshes concrete pooled Redfish connections on behalf of
/// one named caller.
pub struct ConnectionManager {
    instrumentation: carbide_instrument::Instrumentation,
    pool: Arc<NvRedfishClientPool>,
    credentials: Arc<dyn RuntimeCredentialProvider>,
    caller_identity: String,
    auth_mode: RuntimeAuthMode,
}

impl ConnectionManager {
    /// Creates a manager; `caller_identity` names the service requesting credentials.
    /// RED metrics use `instrumentation`; retain its provider while connections run.
    pub fn new(
        pool: Arc<NvRedfishClientPool>,
        credentials: Arc<dyn RuntimeCredentialProvider>,
        caller_identity: String,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Result<Self, CredentialRequestError> {
        if caller_identity.trim().is_empty() {
            return Err(CredentialRequestError::EmptyCallerIdentity);
        }
        Ok(Self {
            instrumentation,
            pool,
            credentials,
            caller_identity,
            auth_mode: RuntimeAuthMode::Basic,
        })
    }

    /// Selects the runtime authentication mechanism. Basic auth is the default.
    pub const fn with_auth_mode(mut self, auth_mode: RuntimeAuthMode) -> Self {
        self.auth_mode = auth_mode;
        self
    }

    /// Acquires credentials and builds a pooled connection.
    pub async fn connect(
        &self,
        endpoint: BmcRef,
        ipmi: Option<Arc<dyn IpmiOps>>,
    ) -> Result<ConnectedBmc<RedfishBmc>, ConnectError> {
        self.connect_with_root(endpoint, ipmi, None).await
    }

    async fn connect_with_root(
        &self,
        endpoint: BmcRef,
        ipmi: Option<Arc<dyn IpmiOps>>,
        root: Option<Credentials>,
    ) -> Result<ConnectedBmc<RedfishBmc>, ConnectError> {
        let connection = self.authenticated_connection(&endpoint, root).await?;
        let selection = endpoint.selection();
        tracing::debug!(
            bmc = %endpoint.address(),
            drivers = %selection.drivers,
            quirks = ?selection.quirks,
            rules_hash = %selection.hash,
            "BMC connected with its selected drivers"
        );
        Ok(ConnectedBmc::new(
            endpoint,
            connection.bmc,
            connection.service_root,
            ipmi,
            self.instrumentation.clone(),
        ))
    }

    /// Evicts every pooled root for the BMC, re-issues credentials, and rebuilds.
    pub async fn refresh(
        &self,
        connected: &mut ConnectedBmc<RedfishBmc>,
    ) -> Result<(), ConnectError> {
        self.pool
            .invalidate_service_roots_for_bmc(connected.endpoint().address());
        let connection = self
            .authenticated_connection(connected.endpoint(), None)
            .await?;
        connected.replace_redfish(connection.bmc, connection.service_root);
        Ok(())
    }

    /// Runs an operation and, in session mode, retries it once after a 401 or
    /// 403 with a freshly issued token.
    ///
    /// In basic mode the provider can only return the same root password, so
    /// a retry would just repeat the failed login against the BMC's lockout
    /// counter; the error is returned directly. Non-authentication errors and
    /// failures from the second attempt are returned without another refresh.
    pub async fn with_auth_retry<T, F>(
        &self,
        connected: &mut ConnectedBmc<RedfishBmc>,
        operation: F,
    ) -> Result<T, AuthRetryError>
    where
        F: AsyncFn(&ConnectedBmc<RedfishBmc>) -> Result<T, PlatformError>,
    {
        match operation(connected).await {
            Ok(value) => Ok(value),
            Err(error) if is_auth_error(&error) && self.auth_mode == RuntimeAuthMode::Session => {
                self.refresh(connected)
                    .await
                    .map_err(AuthRetryError::Refresh)?;
                operation(connected)
                    .await
                    .map_err(AuthRetryError::Operation)
            }
            Err(error) => Err(AuthRetryError::Operation(error)),
        }
    }

    async fn authenticated_connection(
        &self,
        endpoint: &BmcRef,
        root: Option<Credentials>,
    ) -> Result<NvRedfishConnection, ConnectError> {
        let address = endpoint.address();
        let credentials = match root {
            Some(Credentials::UsernamePassword { username, password })
                if !self.pool.authenticates_upstream() =>
            {
                if password.is_empty() {
                    return Err(ConnectError::Credentials(PlatformError::Auth(
                        AuthError::CredentialsUnavailable,
                    )));
                }
                BmcCredentials::new(username, password)
            }
            _ => {
                let request = CredentialRequest::new(
                    self.caller_identity.clone(),
                    endpoint.mac_address(),
                    address,
                    self.auth_mode,
                );
                self.credentials
                    .issue(&request)
                    .await
                    .map_err(ConnectError::Credentials)?
                    .into_credentials()
            }
        };
        observe(
            &self.instrumentation,
            endpoint,
            None,
            "create_client",
            async {
                self.pool
                    .connection_with_bmc_credentials(address, credentials)
                    .await
                    .map_err(PlatformError::from_redfish)
            },
        )
        .await
        .map_err(ConnectError::Transport)
    }
}

/// Connects a service to BMCs through the drivers a site's rules select,
/// authenticating with each BMC's stored root credentials.
pub struct DriverConnector {
    connections: ConnectionManager,
    direct_pool: Arc<NvRedfishClientPool>,
    rules: Rules,
    ipmi_tool: Arc<dyn IPMITool>,
}

/// The pools a [`DriverConnector`] connects through.
pub struct DriverPools {
    /// Carries connections with the stored credentials. When it routes
    /// through nico-bmc-proxy, Redfish connections never read them.
    pub routed: Arc<NvRedfishClientPool>,
    /// Dials BMCs without nico-bmc-proxy, for connections with explicit
    /// credentials the proxy cannot use.
    pub direct: Arc<NvRedfishClientPool>,
}

impl DriverConnector {
    /// `caller_identity` names the service in credential requests, and
    /// `ipmi_tool` serves drivers that restart or reset over IPMI.
    /// RED metrics use `instrumentation`; retain its provider while operations run.
    pub fn new(
        pools: DriverPools,
        credential_reader: Arc<dyn CredentialReader>,
        caller_identity: &str,
        rules: Rules,
        ipmi_tool: Arc<dyn IPMITool>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Result<Self, DriverConnectorError> {
        if pools.direct.authenticates_upstream() {
            return Err(DriverConnectorError::ProxiedDirectPool);
        }
        let credentials: Arc<dyn RuntimeCredentialProvider> =
            if pools.routed.authenticates_upstream() {
                Arc::new(ProxyAuthenticated)
            } else {
                Arc::new(StoredRootCredentials::new(credential_reader))
            };
        let connections = ConnectionManager::new(
            pools.routed,
            credentials,
            caller_identity.to_string(),
            instrumentation,
        )?;
        Ok(Self {
            connections,
            direct_pool: pools.direct,
            rules,
            ipmi_tool,
        })
    }

    /// Resolve the site's rules against existing Explorer inventory, then
    /// check the same IPv6 prerequisites as a connected BMC without BMC I/O.
    pub fn missing_ipv6_http_boot_driver(
        &self,
        report: &EndpointExplorationReport,
    ) -> Result<Option<bmc_platform::Capability>, bmc_drivers::SelectError> {
        let selection =
            bmc_drivers::Drivers::select(&self.rules, &crate::platform_identity(report))?;
        let drivers = bmc_drivers::SelectedDrivers::<RedfishBmc>::resolve(&selection.drivers);
        Ok(crate::capabilities::missing_ipv6_http_boot_driver(&drivers))
    }

    /// Connects to the BMC at `access`, selecting drivers for the identity
    /// `report` recorded and reaching IPMI at the port its first manager names.
    pub fn connect(
        &self,
        access: &BmcAccessInfo,
        report: &EndpointExplorationReport,
    ) -> impl Future<Output = Result<ConnectedBmc<RedfishBmc>, ExploredConnectError>> {
        self.connect_with_ipmi_policy(access, report, false)
    }

    /// Connect for a durably owned mutation, using one IPMI reset attempt.
    /// The HTTP client's existing protocol retry policy is unchanged.
    pub fn connect_without_mutation_retries(
        &self,
        access: &BmcAccessInfo,
        report: &EndpointExplorationReport,
    ) -> impl Future<Output = Result<ConnectedBmc<RedfishBmc>, ExploredConnectError>> {
        self.connect_with_ipmi_policy(access, report, true)
    }

    async fn connect_with_ipmi_policy(
        &self,
        access: &BmcAccessInfo,
        report: &EndpointExplorationReport,
        single_attempt: bool,
    ) -> Result<ConnectedBmc<RedfishBmc>, ExploredConnectError> {
        let endpoint = BmcRef::from_exploration(access, report, &self.rules)?;
        let ipmi = EndpointIpmiOps::new(
            self.ipmi_tool.clone(),
            ipmi_address(&endpoint, report),
            endpoint.credential_key().clone(),
        );
        let ipmi = if single_attempt {
            ipmi.without_restart_retries()
        } else {
            ipmi
        };
        Ok(self
            .connections
            .connect(endpoint, Some(Arc::new(ipmi)))
            .await?)
    }

    /// Connect with the root already resolved for administrator power. Direct Redfish
    /// and IPMI share that credential. Proxied Redfish keeps its delegated authentication.
    pub async fn connect_for_admin_power(
        &self,
        access: &BmcAccessInfo,
        report: &EndpointExplorationReport,
        credentials: Credentials,
    ) -> Result<ConnectedBmc<RedfishBmc>, ExploredConnectError> {
        let endpoint = BmcRef::from_exploration(access, report, &self.rules)?;
        let ipmi = EndpointIpmiOps::new(
            self.ipmi_tool.clone(),
            ipmi_address(&endpoint, report),
            endpoint.credential_key().clone(),
        )
        .with_restart_credentials(credentials.clone());
        Ok(self
            .connections
            .connect_with_root(endpoint, Some(Arc::new(ipmi)), Some(credentials))
            .await?)
    }

    /// Connects to the BMC at `access` with `credentials` instead of its
    /// stored ones, through the direct pool because nico-bmc-proxy
    /// authenticates with the stored credentials. The connection is not
    /// cached, refreshed, or given IPMI, which would use the stored
    /// credentials; its reference still names the root credential key, which
    /// nothing on the connection reads.
    pub async fn connect_with_credentials(
        &self,
        access: &BmcAccessInfo,
        report: &EndpointExplorationReport,
        Credentials::UsernamePassword { username, password }: Credentials,
    ) -> Result<ConnectedBmc<RedfishBmc>, ExploredConnectError> {
        let endpoint = BmcRef::from_exploration(access, report, &self.rules)?;
        if password.is_empty() {
            return Err(ConnectError::Credentials(PlatformError::Auth(
                AuthError::CredentialsUnavailable,
            ))
            .into());
        }
        let address = endpoint.address();
        let connection = observe(
            &self.connections.instrumentation,
            &endpoint,
            None,
            "create_client",
            async {
                self.direct_pool
                    .uncached_connection_with_bmc_credentials(
                        address,
                        BmcCredentials::new(username, password),
                    )
                    .await
                    .map_err(PlatformError::from_redfish)
            },
        )
        .await
        .map_err(ConnectError::Transport)?;
        Ok(ConnectedBmc::new(
            endpoint,
            connection.bmc,
            connection.service_root,
            None,
            self.connections.instrumentation.clone(),
        ))
    }

    /// Reads the identity the service root of the BMC at `address` reports
    /// with no credentials, on the direct pool: a readiness probe that spends
    /// no login attempt, so it works against a BMC still on its factory
    /// password.
    pub async fn anonymous_service_root(
        &self,
        address: SocketAddr,
    ) -> Result<ServiceRootIdentity, PlatformError> {
        self.direct_pool
            .anonymous_service_root(address)
            .await
            .map(|root| ServiceRootIdentity::from_service_root(&root))
            .map_err(PlatformError::from_redfish)
    }

    /// Connects to an unexplored BMC at `access` with explicit `credentials`
    /// (for pre-exploration paths such as initial factory takeover). Selects
    /// drivers from the live `ServiceRoot`, falling back to `Chassis`
    /// manufacturer only when `ServiceRoot` omits both vendor and product (as
    /// power shelves do).
    pub async fn connect_unexplored_with_credentials(
        &self,
        access: &BmcAccessInfo,
        Credentials::UsernamePassword { username, password }: Credentials,
    ) -> Result<ConnectedBmc<RedfishBmc>, ExploredConnectError> {
        if password.is_empty() {
            return Err(ConnectError::Credentials(PlatformError::Auth(
                AuthError::CredentialsUnavailable,
            ))
            .into());
        }
        let ip = parse_uri_host_ip(&access.host).ok_or_else(|| {
            ExploredBmcRefError::Reference(BmcRefError::InvalidIpAddress(access.host.clone()))
        })?;
        let address = SocketAddr::new(ip, access.port.unwrap_or(443));
        let connection = self
            .direct_pool
            .uncached_connection_with_bmc_credentials(
                address,
                BmcCredentials::new(username, password),
            )
            .await
            .map_err(|error| ConnectError::Transport(PlatformError::from_redfish(error)))?;
        let mut identity = PlatformIdentity {
            service_root: ServiceRootIdentity::from_service_root(&connection.service_root),
            ..PlatformIdentity::default()
        };
        // Power shelves omit both Vendor and Product from ServiceRoot; their
        // Chassis manufacturer identifies them. Ignore read errors so an
        // unauthenticated probe or factory-locked BMC still reaches the
        // account operation and reports its real PlatformError.
        if identity.service_root.vendor.is_none()
            && identity.service_root.product.is_none()
            && let Ok(Some(chassis)) = connection.service_root.chassis().await
            && let Ok(members) = chassis.members().await
        {
            identity.chassis = members
                .into_iter()
                .map(|member| ChassisIdentity {
                    id: member.raw().id.clone(),
                    manufacturer: member.raw().manufacturer.clone().flatten(),
                    ..ChassisIdentity::default()
                })
                .collect();
        }
        let endpoint = BmcRef::from_identity(access, identity, &self.rules)?;
        Ok(ConnectedBmc::new(
            endpoint,
            connection.bmc,
            connection.service_root,
            None,
            self.connections.instrumentation.clone(),
        ))
    }

    /// Evicts every cached service root for `address` from both pools so
    /// subsequent connections re-authenticate after a password change.
    pub fn invalidate_bmc(&self, address: SocketAddr) {
        self.connections
            .pool
            .invalidate_service_roots_for_bmc(address);
        self.direct_pool.invalidate_service_roots_for_bmc(address);
    }

    /// Resolves the serial-console transport for an explored BMC without
    /// opening a Redfish connection.
    pub fn console_spec(
        &self,
        report: &EndpointExplorationReport,
    ) -> Result<ConsoleSpec, ExploredConsoleSpecError> {
        crate::console_spec(report, &self.rules)
    }
}

fn ipmi_address(endpoint: &BmcRef, report: &EndpointExplorationReport) -> SocketAddr {
    SocketAddr::new(endpoint.address().ip(), ipmi_port(report))
}

/// The IPMI port used by the connector for an identified endpoint.
pub fn ipmi_port(report: &EndpointExplorationReport) -> u16 {
    report
        .managers
        .first()
        .and_then(|manager| manager.ipmi_port)
        .unwrap_or(carbide_ipmi::DEFAULT_IPMI_PORT)
}

/// Failure from the one-shot authenticated operation API.
#[derive(Debug, Error)]
pub enum AuthRetryError {
    /// Credential refresh or connection reconstruction failed.
    #[error("BMC authentication refresh failed: {0}")]
    Refresh(ConnectError),
    /// The operation failed without a retry or after its only retry.
    #[error("BMC operation failed: {0}")]
    Operation(PlatformError),
}

const fn is_auth_error(error: &PlatformError) -> bool {
    matches!(
        error,
        PlatformError::Auth(AuthError::InvalidCredentials | AuthError::InsufficientPrivilege)
    )
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::net::SocketAddr;
    use std::sync::{Arc, Mutex};

    use arc_swap::ArcSwap;
    use axum::extract::{Request, State};
    use axum::http::header::AUTHORIZATION;
    use axum::middleware::{Next, from_fn_with_state};
    use axum::response::Response;
    use axum::routing::get;
    use axum::{Json, Router};
    use bmc_drivers::Rules;
    use bmc_mock::CombinedServer;
    use bmc_mock::test_support::{lenovo_thinksystem_sr670_router, serve_https};
    use bmc_platform::{AuthError, PlatformError, UnreachableCause};
    use carbide_redfish::nv_redfish::{
        NvRedfishClientPool, RedfishBmc, new_pool, new_proxied_pool,
    };
    use carbide_secrets::credentials::Credentials;
    use carbide_test_support::value_scenarios;
    use carbide_utils::HostPortPair;
    use carbide_utils::redfish::{BmcAccessInfo, redfish_basic_authorization_context};
    use mac_address::MacAddress;
    use model::site_explorer::{ComputerSystem, EndpointExplorationReport, Manager, ServiceRoot};
    use nv_redfish::resource::PowerState;
    use serde_json::json;

    use super::{DriverConnector, DriverPools, ipmi_address, is_auth_error};
    use crate::test_support::{RecordingStore, endpoint};
    use crate::{
        ConnectError, ConnectedBmc, CredentialRequest, DriverConnectorError, ExploredConnectError,
        RuntimeAuthMode,
    };

    fn direct_pool() -> Arc<NvRedfishClientPool> {
        new_pool(Arc::new(ArcSwap::from_pointee(None)))
    }

    /// A pool routed through an unreachable nico-bmc-proxy.
    fn proxied_pool() -> Arc<NvRedfishClientPool> {
        new_proxied_pool(
            HostPortPair::HostAndPort("bmc-proxy.example".to_string(), 1079),
            "tls.crt",
            "tls.key",
            "ca.crt",
        )
    }

    fn try_connector(
        routed: Arc<NvRedfishClientPool>,
        direct: Arc<NvRedfishClientPool>,
        store: &Arc<RecordingStore>,
    ) -> Result<DriverConnector, DriverConnectorError> {
        DriverConnector::new(
            DriverPools { routed, direct },
            store.clone(),
            "test",
            Rules::new(Vec::new()).expect("empty rules are valid"),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
    }

    fn connector(routed: Arc<NvRedfishClientPool>, store: &Arc<RecordingStore>) -> DriverConnector {
        try_connector(routed, direct_pool(), store).expect("the pools are in order")
    }

    /// Explicit credentials would reach nico-bmc-proxy, which authenticates
    /// with the stored ones instead.
    #[test]
    fn a_proxied_direct_pool_is_rejected() {
        assert!(matches!(
            try_connector(direct_pool(), proxied_pool(), &stored_root()),
            Err(DriverConnectorError::ProxiedDirectPool)
        ));
    }

    /// Explorer must use the same catalog decision as the controller. A site
    /// can opt an HPE host out even though its firmware has IPv6 HTTP entries.
    #[test]
    fn hpe_ipv6_boot_capability_follows_site_rules_without_bmc_io() {
        use bmc_platform::{Capability, IdentityMatcher};
        let report = EndpointExplorationReport {
            service_root: Some(ServiceRoot {
                vendor: Some("HPE".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        let store = stored_root();
        let mut connector = connector(direct_pool(), &store);
        connector.rules = bmc_drivers::built_in_rules();
        assert_eq!(
            connector
                .missing_ipv6_http_boot_driver(&report)
                .expect("built-in HPE"),
            None
        );
        let site = || bmc_drivers::Rule::new("site-hpe-override", [IdentityMatcher::vendor("HPE")]);
        for (rule, expected) in [
            // A generic order driver cannot select an IPv6 HTTP entry.
            (
                site().standard([Capability::BootOrder]),
                Capability::BootOrder,
            ),
            // Disabling the driver entirely is also a configuration error, not a transport error.
            (
                site().unsupported([Capability::BootOrder]),
                Capability::BootOrder,
            ),
            // iLO can order the entry but cannot verify active policy without BIOS.
            (site().unsupported([Capability::Bios]), Capability::Bios),
            // A generic profile driver does not own HPE's mandatory IPv6 policy.
            (site().standard([Capability::Bios]), Capability::Bios),
            // The switch driver can set passwords, but cannot apply a host BIOS profile.
            (
                site().drivers([bmc_drivers::Driver::NvidiaSwitchBios]),
                Capability::Bios,
            ),
        ] {
            connector.rules =
                bmc_drivers::rules_with_overrides([rule]).expect("valid site override");
            assert_eq!(
                connector
                    .missing_ipv6_http_boot_driver(&report)
                    .expect("site override"),
                Some(expected)
            );
        }
        assert_eq!(store.reads(), 0);
    }

    fn stored_root() -> Arc<RecordingStore> {
        Arc::new(RecordingStore::new(Ok(Some(Credentials::new(
            "root", "password",
        )))))
    }

    /// nico-bmc-proxy authenticates upstream and strips credentials, so a
    /// proxied connector's Redfish connections must not read the root password.
    #[tokio::test]
    async fn proxied_redfish_connections_never_read_the_stored_password() {
        let proxied = proxied_pool();
        let request = CredentialRequest::new(
            "test".to_string(),
            MacAddress::new([2, 0, 0, 0, 0, 1]),
            "192.0.2.10:443".parse().expect("valid socket address"),
            RuntimeAuthMode::Basic,
        );
        for (name, pool, reads) in [("direct", direct_pool(), 1), ("proxied", proxied, 0)] {
            let store = stored_root();
            connector(pool, &store)
                .connections
                .credentials
                .issue(&request)
                .await
                .unwrap_or_else(|error| panic!("{name} issues credentials: {error}"));
            assert_eq!(store.reads(), reads, "{name}");
        }
    }

    /// A recorded Lenovo BMC served over TLS, the explored report and access
    /// metadata that reach it, and every `Authorization` header it receives.
    struct ExploredMock {
        _server: CombinedServer,
        access: BmcAccessInfo,
        report: EndpointExplorationReport,
        authorizations: Arc<Mutex<Vec<String>>>,
    }

    impl ExploredMock {
        fn serve() -> Self {
            let authorizations = Arc::new(Mutex::new(Vec::new()));
            let router = lenovo_thinksystem_sr670_router().layer(from_fn_with_state(
                authorizations.clone(),
                record_authorization,
            ));
            let (server, base_url) = serve_https("driver-connector", router);
            Self {
                _server: server,
                access: BmcAccessInfo {
                    host: "127.0.0.1".to_string(),
                    port: base_url.port(),
                    mac_address: MacAddress::new([2, 0, 0, 0, 0, 5]),
                },
                report: EndpointExplorationReport {
                    service_root: Some(ServiceRoot {
                        vendor: Some("Lenovo".to_string()),
                        ..Default::default()
                    }),
                    systems: vec![ComputerSystem {
                        id: "1".to_string(),
                        ..Default::default()
                    }],
                    ..Default::default()
                },
                authorizations,
            }
        }

        /// Whether the BMC received requests, all carrying `username` and `password`.
        fn authenticated_only_as(&self, username: &str, password: &str) -> bool {
            let (expected, _) = redfish_basic_authorization_context(username, Some(password));
            let authorizations = self.authorizations.lock().expect("lock is not poisoned");
            !authorizations.is_empty() && authorizations.iter().all(|seen| *seen == expected)
        }
    }

    async fn record_authorization(
        State(authorizations): State<Arc<Mutex<Vec<String>>>>,
        request: Request,
        next: Next,
    ) -> Response {
        if let Some(authorization) = request
            .headers()
            .get(AUTHORIZATION)
            .and_then(|value| value.to_str().ok())
        {
            authorizations
                .lock()
                .expect("lock is not poisoned")
                .push(authorization.to_string());
        }
        next.run(request).await
    }

    async fn power_state(bmc: ConnectedBmc<RedfishBmc>) -> Option<PowerState> {
        bmc.power()
            .expect("a power driver is selected")
            .state()
            .await
            .expect("the power state reads")
    }

    /// Connecting from an explored report authenticates with the stored root
    /// credentials and runs operations through the selected drivers.
    #[tokio::test]
    async fn drivers_backend_connects_from_an_explored_report() {
        let bmc = ExploredMock::serve();
        let store = stored_root();

        let connected = connector(direct_pool(), &store)
            .connect(&bmc.access, &bmc.report)
            .await
            .expect("the explored BMC connects");

        assert_eq!(power_state(connected).await, Some(PowerState::On));
        assert_eq!(store.reads(), 1);
        assert!(bmc.authenticated_only_as("root", "password"));
    }

    /// Explicit credentials reach the BMC directly even when the stored ones
    /// route through nico-bmc-proxy, and the stored ones are never read.
    #[tokio::test]
    async fn explicit_credentials_connect_directly_without_the_stored_ones() {
        let bmc = ExploredMock::serve();
        let store = stored_root();

        let connected = connector(proxied_pool(), &store)
            .connect_with_credentials(
                &bmc.access,
                &bmc.report,
                Credentials::new("operator", "secret"),
            )
            .await
            .expect("the explored BMC connects");

        assert_eq!(power_state(connected).await, Some(PowerState::On));
        assert_eq!(store.reads(), 0);
        assert!(bmc.authenticated_only_as("operator", "secret"));
    }

    #[test]
    fn ipmi_uses_the_first_managers_port_or_the_standard_one() {
        value_scenarios!(run = |ipmi_ports: Vec<Option<u16>>| {
            let report = EndpointExplorationReport {
                // Give SOL a distinct port to verify that management still uses
                // the first manager's IPMI port or falls back to 623.
                systems: vec![ComputerSystem {
                    serial_console_ipmi_port: Some(2623),
                    ..Default::default()
                }],
                managers: ipmi_ports
                    .into_iter()
                    .map(|ipmi_port| Manager { ipmi_port, ..Default::default() })
                    .collect(),
                ..Default::default()
            };
            ipmi_address(&endpoint(BTreeSet::new()), &report).to_string()
        };
            "reported" {
                vec![Some(6230), Some(6231)] => "192.0.2.10:6230".to_string(),
            }
            "standard" {
                vec![] => "192.0.2.10:623".to_string(),
                vec![None, Some(6231)] => "192.0.2.10:623".to_string(),
            }
        );
    }

    #[test]
    fn only_unauthorized_and_forbidden_trigger_one_shot_refresh() {
        value_scenarios!(run = |error: PlatformError| is_auth_error(&error);
            "refresh once" {
                PlatformError::Auth(AuthError::InvalidCredentials) => true,
                PlatformError::Auth(AuthError::InsufficientPrivilege) => true,
            }
            "return directly" {
                PlatformError::Auth(AuthError::PasswordChangeRequired { account_uri: None }) => false,
                PlatformError::Unsupported => false,
                PlatformError::Unreachable {
                    cause: UnreachableCause::Other,
                    message: "connection reset".to_string(),
                } => false,
                PlatformError::LockedDown => false,
            }
        );
    }

    #[tokio::test]
    async fn explicit_credentials_require_a_password() {
        let bmc = ExploredMock::serve();
        let result = connector(direct_pool(), &stored_root())
            .connect_with_credentials(&bmc.access, &bmc.report, Credentials::new("operator", ""))
            .await;
        assert!(matches!(
            result,
            Err(ExploredConnectError::Connect(ConnectError::Credentials(
                PlatformError::Auth(AuthError::CredentialsUnavailable)
            )))
        ));
    }

    /// Without an exploration report, explicit-credential connections select
    /// drivers from the live `ServiceRoot`.
    #[tokio::test]
    async fn explicit_credentials_without_report_select_from_service_root() {
        let bmc = ExploredMock::serve();
        let store = stored_root();
        let connector = DriverConnector::new(
            DriverPools {
                routed: direct_pool(),
                direct: direct_pool(),
            },
            store,
            "test",
            bmc_drivers::built_in_rules(),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("connector builds");

        let connected = connector
            .connect_unexplored_with_credentials(
                &bmc.access,
                Credentials::new("operator", "secret"),
            )
            .await
            .expect("connects from ServiceRoot without an exploration report");

        assert_eq!(
            connected
                .endpoint()
                .driver_map()
                .get(bmc_platform::Capability::Accounts),
            &bmc_drivers::CapabilitySelection::Driver(bmc_drivers::Driver::LenovoXccAccounts)
        );
        assert!(bmc.authenticated_only_as("operator", "secret"));
    }

    /// The readiness probe reads the service root without credentials, so it
    /// spends no login attempt, and reports an address that does not answer as
    /// unreachable.
    #[tokio::test]
    async fn service_root_probe_is_anonymous() {
        let bmc = ExploredMock::serve();
        let connector = connector(direct_pool(), &stored_root());
        let address = SocketAddr::from(([127, 0, 0, 1], bmc.access.port.unwrap()));

        connector
            .anonymous_service_root(address)
            .await
            .expect("reads the service root");
        assert!(bmc.authorizations.lock().unwrap().is_empty());

        let silent = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let unanswered = silent.local_addr().unwrap();
        drop(silent);
        assert!(matches!(
            connector.anonymous_service_root(unanswered).await,
            Err(PlatformError::Unreachable { .. })
        ));
    }

    /// Without an exploration report, a power shelf (whose `ServiceRoot` omits
    /// vendor and product) falls back to reading `Chassis` manufacturer to
    /// select its accounts driver.
    #[tokio::test]
    async fn explicit_credentials_without_report_select_power_shelf_from_chassis() {
        let router = Router::new()
            .route(
                "/redfish/v1",
                get(|| async {
                    Json(json!({
                        "@odata.id": "/redfish/v1",
                        "Id": "RootService",
                        "Name": "Root Service",
                        "Chassis": {"@odata.id": "/redfish/v1/Chassis"},
                        "Links": {"Sessions": {"@odata.id": "/redfish/v1/SessionService/Sessions"}},
                    }))
                }),
            )
            .route(
                "/redfish/v1/Chassis",
                get(|| async {
                    Json(json!({
                        "@odata.id": "/redfish/v1/Chassis",
                        "@odata.type": "#ChassisCollection.ChassisCollection",
                        "Name": "Chassis Collection",
                        "Members": [{"@odata.id": "/redfish/v1/Chassis/powershelf"}],
                    }))
                }),
            )
            .route(
                "/redfish/v1/Chassis/powershelf",
                get(|| async {
                    Json(json!({
                        "@odata.id": "/redfish/v1/Chassis/powershelf",
                        "@odata.type": "#Chassis.v1_23_0.Chassis",
                        "Id": "powershelf",
                        "Name": "PowerShelf",
                        "ChassisType": "Shelf",
                        "Manufacturer": "LITE-ON TECHNOLOGY CORP.",
                    }))
                }),
            );
        let (_server, base_url) = serve_https("power-shelf-connector", router);
        let access = BmcAccessInfo {
            host: "127.0.0.1".to_string(),
            port: base_url.port(),
            mac_address: MacAddress::new([2, 0, 0, 0, 0, 9]),
        };
        let connector = DriverConnector::new(
            DriverPools {
                routed: direct_pool(),
                direct: direct_pool(),
            },
            stored_root(),
            "test",
            bmc_drivers::built_in_rules(),
            carbide_ipmi::test_support(),
            carbide_instrument::Instrumentation::noop(),
        )
        .expect("connector builds");

        let connected = connector
            .connect_unexplored_with_credentials(&access, Credentials::new("root", "secret"))
            .await
            .expect("power shelf connects from Chassis manufacturer");

        assert_eq!(
            connected
                .endpoint()
                .driver_map()
                .get(bmc_platform::Capability::Accounts),
            &bmc_drivers::CapabilitySelection::Driver(
                bmc_drivers::Driver::LiteOnPowerShelfAccounts
            )
        );
    }
}
