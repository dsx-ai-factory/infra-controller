/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{BootController, DriverOutcome, OpCx, PlatformError, Storage};
use nv_redfish::core::{ActionError, Bmc, Reference};
use nv_redfish::oem::dell::OperationApplyTime;
use nv_redfish::schema::volume::{LinksCreate, RaidType, VolumeCreate};

use crate::dell;
use crate::storage::support::RedfishStorageExt as _;

/// Dell iDRAC boot-storage driver; the Lifecycle Controller must be ready
/// before the BOSS controller is reconfigured.
pub(crate) struct IdracBossStorage;

fn raid_type(drive_count: usize) -> Result<RaidType, PlatformError> {
    match drive_count {
        1 => Ok(RaidType::Raid0),
        2 => Ok(RaidType::Raid1),
        count => Err(PlatformError::InvalidResponse {
            message: format!("Dell BOSS requires one or two drives, found {count}"),
        }),
    }
}

/// Summarizes a BOSS detail-read failure without logging response bodies.
fn boss_detail_read_error_summary(error: &PlatformError) -> String {
    match error {
        PlatformError::Bmc { status, .. } => format!("HTTP {status}"),
        PlatformError::Unreachable { .. } => "BMC unreachable".to_string(),
        PlatformError::Timeout { .. } => "timeout".to_string(),
        PlatformError::InvalidResponse { .. } => "invalid response".to_string(),
        PlatformError::NoContent => "empty response body".to_string(),
        PlatformError::LockedDown => "BMC locked down".to_string(),
        PlatformError::NotReady { .. } => "BMC not ready".to_string(),
        _ => "unexpected Redfish error".to_string(),
    }
}

#[async_trait]
impl<B: Bmc> Storage<B> for IdracBossStorage
where
    B::Error: ActionError,
{
    async fn boot_controller(
        &self,
        cx: &OpCx<'_, B>,
    ) -> Result<Option<BootController>, PlatformError> {
        for link in cx.storage_links().await? {
            let id = link.odata_id();
            if id.to_string().contains("BOSS") {
                let controller_id = id.last_segment().map(str::to_owned).ok_or_else(|| {
                    PlatformError::InvalidResponse {
                        message: format!("BOSS controller URI has no identifier: {id}"),
                    }
                })?;
                let drive_count = match link
                    .fetch()
                    .await
                    .map_err(|error| cx.map_redfish_error(error))
                {
                    Ok(storage) => storage.drives.as_ref().map(Vec::len),
                    Err(error @ PlatformError::Auth(_)) => return Err(error),
                    Err(error) => {
                        tracing::warn!(
                            boss_controller_id = %controller_id,
                            error = %boss_detail_read_error_summary(&error),
                            "Could not read Dell BOSS controller details; returning unknown drives"
                        );
                        None
                    }
                };
                return Ok(Some(BootController {
                    id: controller_id,
                    drive_count,
                }));
            }
        }

        Ok(None)
    }

    async fn decommission_controller(
        &self,
        cx: &OpCx<'_, B>,
        controller_id: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        dell::require_lifecycle_controller_ready(cx).await?;
        let response = cx
            .storage_controller(controller_id)
            .await?
            .oem_dell_actions()
            .map_err(|error| cx.map_redfish_error(error))?
            .ok_or(PlatformError::Unsupported)?
            .decommission_controller_drives(Some(OperationApplyTime::Immediate))
            .await
            .map_err(|error| cx.map_redfish_error(error))?;
        dell::job_outcome(cx, response).await
    }

    async fn create_volume(
        &self,
        cx: &OpCx<'_, B>,
        controller_id: &str,
        volume_name: &str,
    ) -> Result<DriverOutcome, PlatformError> {
        if volume_name.is_empty() || volume_name.len() > 15 {
            return Err(PlatformError::InvalidResponse {
                message: "Dell volume name must contain 1 through 15 bytes".to_string(),
            });
        }

        dell::require_lifecycle_controller_ready(cx).await?;
        let controller = cx.storage_controller(controller_id).await?;
        let raw = controller.raw();
        let drive_refs = raw
            .drives
            .as_ref()
            .ok_or_else(|| PlatformError::InvalidResponse {
                message: format!("controller {controller_id} does not report its drives"),
            })?;
        let request = VolumeCreate::builder()
            .with_name(volume_name.to_string())
            .with_raid_type(raid_type(drive_refs.len())?)
            .with_links(
                LinksCreate::builder()
                    .with_drives(drive_refs.iter().map(Reference::from).collect())
                    .build(),
            )
            .build();
        let response = controller
            .volumes()
            .ok_or(PlatformError::Unsupported)?
            .create(&request)
            .await
            .map_err(|error| cx.map_redfish_error(error))?;
        dell::job_outcome(cx, response).await
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::Yields;
    use carbide_test_support::{Case, check_cases_async};
    use serde_json::{Value, json};

    use super::*;
    use crate::test_support::{Fixture, FixtureBmc};

    const SYSTEM: &str = "/redfish/v1/Systems/System.Embedded.1";
    const STORAGE: &str = "/redfish/v1/Systems/System.Embedded.1/Storage";
    const BOSS: &str = "/redfish/v1/Systems/System.Embedded.1/Storage/BOSS.SL.16-1";

    enum BossControllerDoc {
        Unreadable,
        DrivesOmitted,
        Drives(Value),
    }

    /// Builds a Dell storage fixture whose controller document exercises
    /// present, empty, omitted, null, and unreadable controller detail responses.
    async fn boss_fixture(doc: BossControllerDoc) -> FixtureBmc {
        let fixture = Fixture::new(
            "Dell",
            "Integrated Dell Remote Access Controller",
            "System.Embedded.1",
            "iDRAC.Embedded.1",
        )
        .document(
            SYSTEM,
            json!({
                "@odata.id": SYSTEM,
                "Id": "System.Embedded.1",
                "Name": "System",
                "Storage": {"@odata.id": STORAGE},
            }),
        )
        .document(
            STORAGE,
            json!({
                "@odata.id": STORAGE,
                "@odata.type": "#StorageCollection.StorageCollection",
                "Name": "Storage Collection",
                "Members": [{"@odata.id": BOSS}],
            }),
        );
        let fixture = match doc {
            BossControllerDoc::Unreadable => fixture,
            BossControllerDoc::DrivesOmitted => fixture.document(
                BOSS,
                json!({
                    "@odata.id": BOSS,
                    "Id": "BOSS.SL.16-1",
                    "Name": "BOSS controller",
                }),
            ),
            BossControllerDoc::Drives(drives) => fixture.document(
                BOSS,
                json!({
                    "@odata.id": BOSS,
                    "Id": "BOSS.SL.16-1",
                    "Name": "BOSS controller",
                    "Drives": drives,
                }),
            ),
        };
        fixture.build().await
    }

    #[test]
    fn maps_drive_count_to_boss_raid_level() {
        assert_eq!(raid_type(1), Ok(RaidType::Raid0));
        assert_eq!(raid_type(2), Ok(RaidType::Raid1));
        assert!(raid_type(0).is_err());
        assert!(raid_type(3).is_err());
    }

    /// Checks that BOSS discovery preserves reported and unknown drive counts
    /// so cleanup can make its policy decision, and retains the controller ID
    /// when the detail resource cannot be read.
    #[tokio::test]
    async fn boot_controller_preserves_drive_count() {
        check_cases_async(
            [
                // Reported drives preserve the controller used by cleanup.
                Case {
                    scenario: "drives present",
                    input: BossControllerDoc::Drives(json!([
                        {"@odata.id": "/redfish/v1/Drives/drive-1"},
                        {"@odata.id": "/redfish/v1/Drives/drive-2"},
                    ])),
                    expect: Yields(Some(BootController {
                        id: "BOSS.SL.16-1".to_string(),
                        drive_count: Some(2),
                    })),
                },
                // An empty list keeps the controller while exposing zero drives.
                Case {
                    scenario: "drives empty",
                    input: BossControllerDoc::Drives(json!([])),
                    expect: Yields(Some(BootController {
                        id: "BOSS.SL.16-1".to_string(),
                        drive_count: Some(0),
                    })),
                },
                // An omitted list keeps the controller with an unknown count.
                Case {
                    scenario: "drives missing",
                    input: BossControllerDoc::DrivesOmitted,
                    expect: Yields(Some(BootController {
                        id: "BOSS.SL.16-1".to_string(),
                        drive_count: None,
                    })),
                },
                // A null list follows the omitted-list compatibility contract.
                Case {
                    scenario: "drives null",
                    input: BossControllerDoc::Drives(Value::Null),
                    expect: Yields(Some(BootController {
                        id: "BOSS.SL.16-1".to_string(),
                        drive_count: None,
                    })),
                },
                // A failed detail read keeps the collection-derived ID with an unknown count.
                Case {
                    scenario: "controller detail unreadable",
                    input: BossControllerDoc::Unreadable,
                    expect: Yields(Some(BootController {
                        id: "BOSS.SL.16-1".to_string(),
                        drive_count: None,
                    })),
                },
            ],
            |doc| async move {
                let bmc = boss_fixture(doc).await;
                let cx = bmc.cx().await;
                IdracBossStorage.boot_controller(&cx).await
            },
        )
        .await;
    }
}
