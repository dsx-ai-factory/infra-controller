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

use carbide_uuid::machine::MachineId;
use config_version::ConfigVersion;
use model::machine::bios_settings::{BiosAttributes, BiosSettingsGeneration, HostBiosSettings};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::{ConditionalWrite, DatabaseError, DatabaseResult};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppliedGeneration {
    Desired,
    Approved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BiosSettingsSuperseded;

async fn load_for_update(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> DatabaseResult<(ConfigVersion, HostBiosSettings)> {
    let query = r#"
        SELECT version, host_profile->'bios_settings'
        FROM machines
        WHERE id = $1
        FOR UPDATE
    "#;
    let (version, settings): (ConfigVersion, Option<Json<HostBiosSettings>>) =
        sqlx::query_as(query)
            .bind(machine_id)
            .fetch_optional(txn)
            .await
            .map_err(|error| DatabaseError::query(query, error))?
            .ok_or_else(|| DatabaseError::NotFoundError {
                kind: "machine",
                id: machine_id.to_string(),
            })?;
    Ok((
        version,
        settings.map(|settings| settings.0).unwrap_or_default(),
    ))
}

async fn store(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    settings: &HostBiosSettings,
    machine_version: Option<ConfigVersion>,
) -> DatabaseResult<()> {
    let query = r#"
        UPDATE machines
        SET host_profile = jsonb_set(host_profile, '{bios_settings}', $2),
            version = COALESCE($3, version)
        WHERE id = $1
    "#;
    sqlx::query(query)
        .bind(machine_id)
        .bind(Json(settings))
        .bind(machine_version)
        .execute(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

pub async fn get(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> DatabaseResult<HostBiosSettings> {
    let query = "SELECT host_profile->'bios_settings' FROM machines WHERE id = $1";
    let settings: Option<Json<HostBiosSettings>> = sqlx::query_scalar(query)
        .bind(machine_id)
        .fetch_optional(txn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?
        .ok_or_else(|| DatabaseError::NotFoundError {
            kind: "machine",
            id: machine_id.to_string(),
        })?;
    Ok(settings.map(|settings| settings.0).unwrap_or_default())
}

pub async fn set_desired(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    attributes: BiosAttributes,
) -> DatabaseResult<HostBiosSettings> {
    let (machine_version, current) = load_for_update(txn, machine_id).await?;
    let Some(next) = current.with_desired(attributes) else {
        return Ok(current);
    };
    store(txn, machine_id, &next, Some(machine_version.increment())).await?;
    Ok(next)
}

pub async fn approve_pending(
    txn: &mut PgConnection,
    machine_id: &MachineId,
) -> DatabaseResult<Option<BiosSettingsGeneration>> {
    let (_, current) = load_for_update(txn, machine_id).await?;
    let Some(next) = current.with_approval() else {
        return Ok(current.pending_version().and(current.approved));
    };
    store(txn, machine_id, &next, None).await?;
    Ok(next.approved)
}

pub async fn record_configured(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    version: ConfigVersion,
) -> DatabaseResult<()> {
    let (_, current) = load_for_update(txn, machine_id).await?;
    if let Some(next) = current.with_configured(version) {
        store(txn, machine_id, &next, None).await?;
    }
    Ok(())
}

pub async fn mark_applied(
    txn: &mut PgConnection,
    machine_id: &MachineId,
    generation: &BiosSettingsGeneration,
    source: AppliedGeneration,
) -> DatabaseResult<ConditionalWrite<(), BiosSettingsSuperseded>> {
    let (_, current) = load_for_update(txn, machine_id).await?;
    let still_current = match source {
        AppliedGeneration::Desired => current.desired.as_ref(),
        AppliedGeneration::Approved => current.approved.as_ref(),
    } == Some(generation);
    let next = still_current
        .then(|| current.with_applied(generation))
        .flatten();
    let Some(next) = next else {
        return Ok(ConditionalWrite::NotApplied(BiosSettingsSuperseded));
    };
    if next != current {
        store(txn, machine_id, &next, None).await?;
    }
    Ok(ConditionalWrite::Applied(()))
}

#[cfg(test)]
mod tests {
    use carbide_uuid::machine::{MachineIdSource, MachineType};
    use serde_json::json;
    use sqlx::PgPool;

    use super::*;
    use crate::TransactionVending as _;

    fn host_machine_id(marker: u8) -> MachineId {
        let mut hardware_id = [0u8; 32];
        hardware_id[0] = marker;
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            hardware_id,
            MachineType::Host,
        )
    }

    async fn seed_machine(
        txn: &mut PgConnection,
        machine_id: &MachineId,
    ) -> Result<ConfigVersion, sqlx::Error> {
        sqlx::query_scalar(
            r#"
            INSERT INTO machines (id, dpf)
            VALUES ($1, '{"enabled": false, "used_for_ingestion": false}'::jsonb)
            RETURNING version
            "#,
        )
        .bind(machine_id)
        .fetch_one(txn)
        .await
    }

    async fn machine_version(
        txn: &mut PgConnection,
        machine_id: &MachineId,
    ) -> Result<ConfigVersion, sqlx::Error> {
        sqlx::query_scalar("SELECT version FROM machines WHERE id = $1")
            .bind(machine_id)
            .fetch_one(txn)
            .await
    }

    fn attributes(value: serde_json::Value) -> BiosAttributes {
        serde_json::from_value(value).expect("an object")
    }

    #[crate::sqlx_test]
    async fn desired_settings_version_the_machine_and_keep_its_host_profile(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = host_machine_id(1);
        let initial_version = seed_machine(txn.as_mut(), &machine_id).await?;
        sqlx::query(
            r#"UPDATE machines SET host_profile = '{"disable_lockdown": true}'::jsonb WHERE id = $1"#,
        )
        .bind(machine_id)
        .execute(txn.as_mut())
        .await?;

        assert_eq!(
            get(txn.as_mut(), &machine_id).await?,
            HostBiosSettings::default()
        );
        let first = set_desired(txn.as_mut(), &machine_id, attributes(json!({"A": "On"}))).await?;
        assert_eq!(first.desired_attributes(), &attributes(json!({"A": "On"})));
        assert_eq!(get(txn.as_mut(), &machine_id).await?, first);
        assert_eq!(
            machine_version(txn.as_mut(), &machine_id)
                .await?
                .version_nr(),
            initial_version.version_nr() + 1
        );
        let disable_lockdown: bool = sqlx::query_scalar(
            "SELECT (host_profile->>'disable_lockdown')::boolean FROM machines WHERE id = $1",
        )
        .bind(machine_id)
        .fetch_one(txn.as_mut())
        .await?;
        assert!(disable_lockdown);

        let unchanged =
            set_desired(txn.as_mut(), &machine_id, attributes(json!({"A": "On"}))).await?;
        assert_eq!(unchanged, first);
        assert_eq!(
            machine_version(txn.as_mut(), &machine_id)
                .await?
                .version_nr(),
            initial_version.version_nr() + 1,
            "the same map creates no new version"
        );

        assert!(matches!(
            set_desired(txn.as_mut(), &host_machine_id(2), BiosAttributes::new()).await,
            Err(DatabaseError::NotFoundError { .. })
        ));
        Ok(())
    }

    #[crate::sqlx_test]
    async fn an_applied_generation_must_be_configured_and_still_current(
        pool: PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut txn = pool.txn_begin().await?;
        let machine_id = host_machine_id(3);
        seed_machine(txn.as_mut(), &machine_id).await?;
        let first = set_desired(txn.as_mut(), &machine_id, attributes(json!({"A": "On"}))).await?;
        let first_generation = first.desired.clone().unwrap();

        let approved = approve_pending(txn.as_mut(), &machine_id).await?;
        assert_eq!(approved, Some(first_generation.clone()));
        assert_eq!(approve_pending(txn.as_mut(), &machine_id).await?, approved);

        let second =
            set_desired(txn.as_mut(), &machine_id, attributes(json!({"A": "Off"}))).await?;
        assert_eq!(
            mark_applied(
                txn.as_mut(),
                &machine_id,
                &first_generation,
                AppliedGeneration::Approved
            )
            .await?,
            ConditionalWrite::NotApplied(BiosSettingsSuperseded),
            "a version no boot configuration pass wrote or found is not applied"
        );
        record_configured(txn.as_mut(), &machine_id, first_generation.version).await?;
        assert_eq!(
            mark_applied(
                txn.as_mut(),
                &machine_id,
                &first_generation,
                AppliedGeneration::Desired
            )
            .await?,
            ConditionalWrite::NotApplied(BiosSettingsSuperseded),
            "a superseded desired generation is not recorded as applied"
        );
        assert_eq!(
            mark_applied(
                txn.as_mut(),
                &machine_id,
                &first_generation,
                AppliedGeneration::Approved
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        let stored = get(txn.as_mut(), &machine_id).await?;
        assert_eq!(stored.applied, Some(first_generation));
        assert_eq!(stored.approved, None);
        assert_eq!(stored.pending_version(), second.desired_version());

        let second_generation = second.desired.unwrap();
        record_configured(txn.as_mut(), &machine_id, second_generation.version).await?;
        assert_eq!(
            mark_applied(
                txn.as_mut(),
                &machine_id,
                &second_generation,
                AppliedGeneration::Desired
            )
            .await?,
            ConditionalWrite::Applied(())
        );
        assert_eq!(
            get(txn.as_mut(), &machine_id).await?.pending_version(),
            None
        );
        assert_eq!(approve_pending(txn.as_mut(), &machine_id).await?, None);
        Ok(())
    }
}
