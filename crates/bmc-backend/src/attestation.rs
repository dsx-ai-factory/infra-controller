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

use bmc_drivers::CatalogError;
use bmc_platform::{Attestation, PlatformError};
use bmc_runtime::BoundDriver;
use carbide_redfish::nv_redfish::RedfishBmc;
use libredfish::Redfish;
use libredfish::model::component_integrity::{
    CaCertificate as LibredfishCaCertificate, ComponentIntegrity as LibredfishComponentIntegrity,
};
use libredfish::model::software_inventory::SoftwareInventory as LibredfishSoftwareInventory;
use nv_redfish::schema::certificate::Certificate;
use nv_redfish::schema::component_integrity::ComponentIntegrity;
use nv_redfish::schema::software_inventory::SoftwareInventory;
use serde_json::{Value, json};

use crate::BackendBmc;
use crate::convert::platform_error;

impl BackendBmc {
    /// See [`bmc_runtime::ConnectedBmc::attestation`].
    pub fn attestation(&self) -> Result<BackendAttestation<'_>, CatalogError> {
        match self {
            Self::Libredfish(client) => Ok(BackendAttestation::Libredfish(client.as_ref())),
            Self::Drivers(bmc) => bmc.attestation().map(BackendAttestation::Drivers),
        }
    }
}

/// The hardware attestation operations of a [`BackendBmc`].
pub enum BackendAttestation<'a> {
    Libredfish(&'a dyn Redfish),
    Drivers(BoundDriver<'a, dyn Attestation<RedfishBmc>, RedfishBmc>),
}

impl BackendAttestation<'_> {
    /// See [`Attestation::components`].
    ///
    /// Returns [`PlatformError::Unsupported`] when the BMC advertises no
    /// `ComponentIntegrity` collection.
    pub async fn components(&self) -> Result<Vec<Arc<ComponentIntegrity>>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let service_root = client.get_service_root().await.map_err(platform_error)?;
                if service_root.component_integrity.is_none() {
                    return Err(PlatformError::Unsupported);
                }
                let integrities = client
                    .get_component_integrities()
                    .await
                    .map_err(platform_error)?;
                integrities
                    .members
                    .into_iter()
                    .map(component_integrity_from_libredfish)
                    .collect()
            }
            Self::Drivers(attestation) => attestation.components().await,
        }
    }

    /// See [`Attestation::firmware_for_component`].
    pub async fn firmware_for_component(
        &self,
        component_id: &str,
    ) -> Result<Arc<SoftwareInventory>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let inventory = client
                    .get_firmware_for_component(component_id)
                    .await
                    .map_err(platform_error)?;
                software_inventory_from_libredfish(inventory)
            }
            Self::Drivers(attestation) => attestation.firmware_for_component(component_id).await,
        }
    }

    /// See [`Attestation::ca_certificate`].
    ///
    /// libredfish reads the certificate from `link`, which exploration or
    /// discovery recorded; drivers resolve it from `component_id` and ignore
    /// `link`.
    pub async fn ca_certificate(
        &self,
        component_id: &str,
        link: Option<&str>,
    ) -> Result<Arc<Certificate>, PlatformError> {
        match self {
            Self::Libredfish(client) => {
                let Some(link) = link else {
                    return Err(PlatformError::Unsupported);
                };
                let certificate = client
                    .get_component_ca_certificate(link)
                    .await
                    .map_err(platform_error)?;
                certificate_from_libredfish(link, certificate)
            }
            Self::Drivers(attestation) => attestation.ca_certificate(component_id).await,
        }
    }
}

fn component_integrity_from_libredfish(
    component: LibredfishComponentIntegrity,
) -> Result<Arc<ComponentIntegrity>, PlatformError> {
    let id = component.id.clone();
    let mut value =
        serde_json::to_value(component).map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to serialize libredfish ComponentIntegrity {id}: {error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert(
            "@odata.id".to_string(),
            Value::String(format!("/redfish/v1/ComponentIntegrity/{id}")),
        );
        if map.get("TargetComponentURI").is_none_or(Value::is_null) {
            map.insert(
                "TargetComponentURI".to_string(),
                Value::String(String::new()),
            );
        }
    }
    serde_json::from_value::<ComponentIntegrity>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish ComponentIntegrity {id}: {error}"),
        })
}

fn software_inventory_from_libredfish(
    inventory: LibredfishSoftwareInventory,
) -> Result<Arc<SoftwareInventory>, PlatformError> {
    let odata_id = if inventory.odata.odata_id.is_empty() {
        format!(
            "/redfish/v1/UpdateService/FirmwareInventory/{}",
            inventory.id
        )
    } else {
        inventory.odata.odata_id
    };
    let value = json!({
        "@odata.id": odata_id,
        "Id": inventory.id,
        "Name": inventory.id,
        "Version": inventory.version,
    });
    serde_json::from_value::<SoftwareInventory>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish SoftwareInventory: {error}"),
        })
}

fn certificate_from_libredfish(
    link: &str,
    certificate: LibredfishCaCertificate,
) -> Result<Arc<Certificate>, PlatformError> {
    let mut value =
        serde_json::to_value(certificate).map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to serialize libredfish CaCertificate {link}: {error}"),
        })?;
    if let Value::Object(map) = &mut value {
        map.insert("@odata.id".to_string(), Value::String(link.to_string()));
    }
    serde_json::from_value::<Certificate>(value)
        .map(Arc::new)
        .map_err(|error| PlatformError::InvalidResponse {
            message: format!("failed to convert libredfish CaCertificate {link}: {error}"),
        })
}

#[cfg(test)]
mod tests {
    use libredfish::model::ODataId;
    use libredfish::model::component_integrity::{
        IdentityAuthentication, ResponderAuthentication, SPDMActions, SPDMData,
        SPDMGetSignedMeasurements, SlotInfo,
    };
    use nv_redfish::component_integrity::ComponentIntegrityType;

    use super::*;

    #[test]
    fn converts_libredfish_component_integrity_with_spdm_links_and_actions() {
        let component = LibredfishComponentIntegrity {
            component_integrity_enabled: true,
            component_integrity_type: "SPDM".to_string(),
            component_integrity_type_version: "1.1.0".to_string(),
            id: "HGX_ERoT_GPU_0".to_string(),
            name: "HGX_ERoT_GPU_0".to_string(),
            target_component_uri: None,
            spdm: Some(SPDMData {
                identity_authentication: IdentityAuthentication {
                    responder_authentication: ResponderAuthentication {
                        component_certificate: Some(ODataId {
                            odata_id: "/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain"
                                .to_string(),
                        }),
                    },
                },
                requester: ODataId {
                    odata_id: "/redfish/v1/Managers/HGX_BMC_0".to_string(),
                },
            }),
            actions: Some(SPDMActions {
                get_signed_measurements: Some(SPDMGetSignedMeasurements {
                    action_info: None,
                    target: "/redfish/v1/ComponentIntegrity/HGX_ERoT_GPU_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements".to_string(),
                }),
            }),
            links: None,
        };

        let converted = component_integrity_from_libredfish(component).expect("converted");
        assert_eq!(converted.id, "HGX_ERoT_GPU_0");
        assert_eq!(converted.component_integrity_enabled, Some(true));
        assert_eq!(
            converted.component_integrity_type,
            ComponentIntegrityType::Spdm
        );
        assert_eq!(converted.component_integrity_type_version, "1.1.0");
        let cert_id = converted
            .spdm
            .as_ref()
            .and_then(|spdm| {
                spdm.identity_authentication
                    .as_ref()
                    .and_then(Option::as_ref)
            })
            .and_then(|id| {
                id.responder_authentication
                    .as_ref()
                    .and_then(Option::as_ref)
            })
            .and_then(|resp| resp.component_certificate.as_ref())
            .map(|cert| cert.id().to_string());
        assert_eq!(
            cert_id.as_deref(),
            Some("/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain")
        );
        let target = converted
            .actions
            .as_ref()
            .and_then(|actions| actions.spdm_get_signed_measurements.as_ref())
            .map(|action| action.target.as_str());
        assert_eq!(
            target,
            Some(
                "/redfish/v1/ComponentIntegrity/HGX_ERoT_GPU_0/Actions/ComponentIntegrity.SPDMGetSignedMeasurements"
            )
        );
    }

    #[test]
    fn converts_libredfish_ca_certificate() {
        let cert = LibredfishCaCertificate {
            certificate_string: "-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n"
                .to_string(),
            certificate_type: "PEMchain".to_string(),
            certificate_usage_types: vec!["Device".to_string()],
            id: "CertChain".to_string(),
            name: "HGX_ERoT_GPU_0 Certificate Chain".to_string(),
            spdm: SlotInfo { slot_id: 0 },
        };

        let converted = certificate_from_libredfish(
            "/redfish/v1/Chassis/HGX_ERoT_GPU_0/Certificates/CertChain",
            cert,
        )
        .expect("converted");
        assert_eq!(converted.id, "CertChain");
        assert_eq!(
            converted
                .certificate_string
                .as_ref()
                .and_then(Option::as_deref),
            Some("-----BEGIN CERTIFICATE-----\nMIIB\n-----END CERTIFICATE-----\n")
        );
        assert_eq!(
            converted
                .spdm
                .as_ref()
                .and_then(|spdm| spdm.slot_id.flatten()),
            Some(0)
        );
    }

    #[test]
    fn converts_libredfish_software_inventory() {
        let inventory: LibredfishSoftwareInventory = serde_json::from_value(json!({
            "@odata.id": "/redfish/v1/UpdateService/FirmwareInventory/HGX_FW_GPU_0",
            "@odata.type": "#SoftwareInventory.v1_4_0.SoftwareInventory",
            "Id": "HGX_FW_GPU_0",
            "Version": "96.00.89.00.01",
        }))
        .expect("libredfish SoftwareInventory");

        let converted = software_inventory_from_libredfish(inventory).expect("converted");
        assert_eq!(converted.id, "HGX_FW_GPU_0");
        assert_eq!(
            converted.version.as_ref().and_then(Option::as_deref),
            Some("96.00.89.00.01")
        );
    }
}
