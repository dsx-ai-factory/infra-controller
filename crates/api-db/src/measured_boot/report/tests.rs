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

use std::collections::HashMap;

use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
use measured_boot::pcr::PcrRegisterValue;
use measured_boot::records::MeasurementApprovedType;
use model::hardware_info::{DmiData, HardwareInfo};
use model::machine::{CURRENT_STATE_MODEL_VERSION, ManagedHostState};

use crate::measured_boot::interface::site::{
    get_approval_for_profile_id, insert_into_approved_profiles,
};
use crate::measured_boot::{bundle, profile, report};
use crate::{DatabaseError, TransactionVending as _};

#[crate::sqlx_test]
async fn profile_mismatch_stops_report_matching_and_enrollment(
    pool: sqlx::PgPool,
) -> Result<(), Box<dyn std::error::Error>> {
    let mut txn = pool.txn_begin().await?;
    let machine_id = MachineId::new(
        MachineIdSource::ProductBoardChassisSerial,
        [0x79; 32],
        MachineType::Host,
    );
    crate::machine::create(
        &mut txn,
        None,
        &machine_id,
        ManagedHostState::Ready,
        None,
        CURRENT_STATE_MODEL_VERSION,
    )
    .await?;
    let hardware = HardwareInfo {
        dmi_data: Some(DmiData {
            sys_vendor: "NVIDIA".into(),
            product_name: "test-host".into(),
            bios_version: "1.2.3".into(),
            ..Default::default()
        }),
        ..Default::default()
    };
    crate::machine_topology::create_or_update(&mut txn, &machine_id, &hardware).await?;
    let other = profile::new(
        &mut txn,
        None,
        &HashMap::from([("sys_vendor".into(), "other-vendor".into())]),
    )
    .await?;
    // Rechecking unseen attributes must leave profile creation to a fresh submission.
    let profiles_before = profile::get_all(&mut *txn).await?.len();
    let result = super::check_report_profile(&mut txn, machine_id, other.profile_id).await;
    assert!(matches!(
        result,
        Err(DatabaseError::UnconfirmedMeasurementProfile { current: None, .. })
    ));
    assert_eq!(profile::get_all(&mut *txn).await?.len(), profiles_before);

    let report = report::new(
        &mut txn,
        machine_id,
        &[PcrRegisterValue {
            pcr_register: 0,
            sha_any: "aa".into(),
        }],
    )
    .await?;
    let current_profile = super::profile_for_machine(&mut txn, machine_id).await?;
    insert_into_approved_profiles(
        &mut txn,
        other.profile_id,
        MeasurementApprovedType::Oneshot,
        None,
        None,
    )
    .await?;

    let matching = super::JournalData::new_from_values(
        &mut txn,
        machine_id,
        other.profile_id,
        &report.pcr_values(),
    )
    .await;
    assert!(
        matches!(matching, Err(DatabaseError::UnconfirmedMeasurementProfile { current: Some(profile), .. }) if profile == current_profile),
        "{matching:?}"
    );
    let result = super::maybe_auto_approve_profile(&mut txn, &report, other.profile_id).await;
    assert!(
        matches!(result, Err(DatabaseError::UnconfirmedMeasurementProfile { current: Some(profile), .. }) if profile == current_profile),
        "{result:?}"
    );
    assert!(
        get_approval_for_profile_id(&mut *txn, other.profile_id)
            .await?
            .is_some()
    );
    for profile_id in [current_profile, other.profile_id] {
        assert!(
            bundle::get_all_for_profile_id(&mut txn, profile_id)
                .await?
                .is_empty(),
            "unexpected bundle in profile {profile_id}"
        );
    }
    Ok(())
}
