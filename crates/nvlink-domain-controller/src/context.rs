/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::sync::Arc;

use carbide_rack_controller::firmware_object::FirmwareObjectFetcher;
use carbide_secrets::credentials::CredentialManager;
use component_manager::component_manager::ComponentManager;
use component_manager::config::SwitchMtlsService;
use component_manager::{NvosUpdateManager, RackFirmwareUpdateManager};
use model::nvlink_domain::NvLinkDomainMemberSource;
use model::rack_type::RackProfileConfig;
use sqlx::PgPool;
use state_controller::state_handler::StateHandlerContextObjects;

/// Context types shared by Domain lifecycle handlers.
pub struct NvLinkDomainStateHandlerContext;

/// Services shared by Domain ingestion, maintenance, and deletion.
#[derive(Clone)]
pub struct NvLinkDomainStateHandlerServices {
    /// Database pool for inventory reads and lifecycle persistence.
    pub db_pool: PgPool,
    /// Rack profiles selecting each member rack's firmware source.
    pub rack_profiles: Arc<RackProfileConfig>,
    /// Fetches SOT firmware-object documents selected by rack profiles.
    pub firmware_object_fetcher: Arc<dyn FirmwareObjectFetcher>,
    /// Supplies device credentials for firmware inventory.
    pub credential_manager: Arc<dyn CredentialManager>,
    /// Backend for rack-scoped firmware updates; None leaves firmware unconfigured.
    pub rack_firmware_update_manager: Option<Arc<dyn RackFirmwareUpdateManager>>,
    /// Backend for rack-scoped NVOS updates; None leaves NVOS unconfigured.
    pub nvos_update_manager: Option<Arc<dyn NvosUpdateManager>>,
    /// Switch operations for NMX-C cluster configuration.
    pub component_manager: Option<Arc<ComponentManager>>,
    /// Explicit services selected by `[switch_state_controller].switch_mtls_services`.
    pub switch_mtls_services: Vec<SwitchMtlsService>,
    /// Inventory declared members are matched against to find their trays.
    pub member_source: NvLinkDomainMemberSource,
}

impl StateHandlerContextObjects for NvLinkDomainStateHandlerContext {
    type Services = NvLinkDomainStateHandlerServices;
    type ObjectMetrics = ();
}
