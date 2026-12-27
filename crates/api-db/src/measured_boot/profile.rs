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

/*!
 *  Code for working the measurement_system_profiles and measurement_system_profiles_attrs
 *  tables in the database, leveraging the profile-specific record types.
 */

use std::collections::HashMap;

use carbide_uuid::machine::MachineId;
use carbide_uuid::measured_boot::MeasurementSystemProfileId;
use itertools::Itertools;
use measured_boot::profile::MeasurementSystemProfile;
use measured_boot::records::{MeasurementSystemProfileAttrRecord, MeasurementSystemProfileRecord};
use sqlx::PgConnection;

use crate::db_read::{AsDbReader, DbReader};
use crate::measured_boot::interface::common;
use crate::measured_boot::interface::common::acquire_advisory_txn_lock;
use crate::measured_boot::interface::profile::{
    delete_profile_attr_records_for_id, delete_profile_record_for_id, get_all_measurement_profiles,
    get_machines_for_profile_id, get_measurement_profile_attrs_for_profile_id,
    get_measurement_profile_record_by_attrs, get_measurement_profile_record_by_id,
    get_measurement_profile_record_by_name, insert_measurement_profile_attr_records,
    insert_measurement_profile_record, rename_profile_for_profile_id,
    rename_profile_for_profile_name,
};
use crate::{DatabaseError, DatabaseResult};

/// Reports and promotions can evaluate the same profile concurrently. Changes
/// to its revocations must have a stable set of committed reports to reconcile.
/// Acquire the profile lock before writing reports or taking a bundle creation
/// lock. Read matching bundles after acquiring it so committed changes are visible.
pub(super) enum BundleAccess {
    Evaluate,
    ChangeRevocations,
}

impl BundleAccess {
    pub(super) async fn lock(
        self,
        txn: &mut crate::Transaction<'_>,
        profile_id: MeasurementSystemProfileId,
    ) -> DatabaseResult<()> {
        let query = match self {
            Self::Evaluate => {
                "SELECT profile_id FROM measurement_system_profiles WHERE profile_id = $1 FOR SHARE"
            }
            Self::ChangeRevocations => {
                "SELECT profile_id FROM measurement_system_profiles WHERE profile_id = $1 FOR NO KEY UPDATE"
            }
        };
        sqlx::query(query)
            .bind(profile_id)
            .fetch_one(txn.as_mut())
            .await
            .map_err(|error| {
                DatabaseError::new("lock measured-boot profile for bundle matching", error)
            })?;
        Ok(())
    }
}

pub async fn new(
    txn: &mut crate::Transaction<'_>,
    name: Option<String>,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<MeasurementSystemProfile> {
    let profile_name = match name {
        Some(name) => name,
        None => common::generate_name()?,
    };
    create_measurement_profile(txn, profile_name, attrs).await
}

/// from_info_and_attrs creates a new system profile
/// from the base record and its values.
pub fn from_info_and_attrs(
    info: MeasurementSystemProfileRecord,
    attrs: Vec<MeasurementSystemProfileAttrRecord>,
) -> DatabaseResult<MeasurementSystemProfile> {
    Ok(MeasurementSystemProfile {
        profile_id: info.profile_id,
        name: info.name,
        ts: info.ts,
        attrs,
    })
}

pub async fn match_from_attrs_or_new(
    txn: &mut crate::Transaction<'_>,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<MeasurementSystemProfile> {
    if let Some(profile) = match_from_attrs(txn, attrs).await? {
        return Ok(profile);
    }

    // Another submission may create a matching profile while we wait.
    acquire_advisory_txn_lock(txn, &attr_map_to_string(attrs)).await?;
    match match_from_attrs(txn, attrs).await? {
        Some(profile) => Ok(profile),
        None => create_measurement_profile_locked(txn, common::generate_name()?, attrs).await,
    }
}

/// Loads a profile and its attributes by ID. An unknown ID returns
/// [`DatabaseError::NotFoundError`] with kind `"MeasurementSystemProfile"`.
/// As with [`load_from_name`] and [`load_from_attrs`], each query borrows the
/// caller's reader. The lookup does not start a transaction or guarantee one snapshot.
///
/// ```rust,no_run
/// use std::collections::HashMap;
///
/// use carbide_uuid::measured_boot::MeasurementSystemProfileId;
/// use db::db_read::AsDbReader;
/// use db::measured_boot::profile;
/// use measured_boot::profile::MeasurementSystemProfile;
///
/// enum Lookup {
///     Id(MeasurementSystemProfileId),
///     Name(String),
///     Exact(HashMap<String, String>),
/// }
///
/// async fn lookup(
///     db: &mut impl AsDbReader,
///     key: Lookup,
/// ) -> db::DatabaseResult<Option<MeasurementSystemProfile>> {
///     match key {
///         Lookup::Id(id) => profile::load_from_id(db, id).await.map(Some),
///         Lookup::Name(name) => profile::load_from_name(db, name).await.map(Some),
///         Lookup::Exact(attrs) => profile::load_from_attrs(db, &attrs).await,
///     }
/// }
/// ```
pub async fn load_from_id<DB: AsDbReader>(
    conn: &mut DB,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<MeasurementSystemProfile> {
    get_measurement_profile_by_id(conn, profile_id).await
}

/// Loads a profile and its attributes by name. An unknown name returns
/// [`DatabaseError::NotFoundError`] with kind `"MeasurementSystemProfile"`.
pub async fn load_from_name<DB: AsDbReader>(
    conn: &mut DB,
    name: String,
) -> DatabaseResult<MeasurementSystemProfile> {
    get_measurement_profile_by_name(conn, name).await
}

/// Looks up a profile by its exact attribute set and loads its attributes.
/// Returns `None` if no set matches. For a most-specific subset match, use [`match_from_attrs`].
pub async fn load_from_attrs<DB: AsDbReader>(
    conn: &mut DB,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    let info = get_measurement_profile_record_by_attrs(conn, attrs).await?;
    match info {
        Some(info) => {
            let attrs =
                get_measurement_profile_attrs_for_profile_id(conn.as_db_reader(), info.profile_id)
                    .await?;
            Ok(Some(MeasurementSystemProfile {
                profile_id: info.profile_id,
                name: info.name,
                ts: info.ts,
                attrs,
            }))
        }
        None => Ok(None),
    }
}

////////////////////////////////////////////////////////////////
/// intersects_with is used to check if the current
/// MeasurementSystemProfile intersects with the provided attrs.
////////////////////////////////////////////////////////////////
pub fn intersects_with(
    profile: &MeasurementSystemProfile,
    machine_attrs: &HashMap<String, String>,
) -> DatabaseResult<bool> {
    if profile.attrs.len() > machine_attrs.len() {
        return Ok(false);
    }
    Ok(profile.attrs.iter().all(|record| {
        if let Some(machine_attr_value) = machine_attrs.get(&record.key) {
            machine_attr_value == &record.value
        } else {
            false
        }
    }))
}

pub async fn delete_for_id(
    txn: &mut PgConnection,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    delete_profile_for_id(txn, profile_id).await
}

pub async fn delete_for_name(
    txn: &mut PgConnection,
    name: String,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    delete_profile_for_name(txn, name).await
}

/// rename_for_id renames a MeasurementSystemProfile based on its ID.
pub async fn rename_for_id(
    txn: &mut PgConnection,
    system_profile_id: MeasurementSystemProfileId,
    new_system_profile_name: String,
) -> DatabaseResult<MeasurementSystemProfile> {
    from_info_and_attrs(
        rename_profile_for_profile_id(txn, system_profile_id, new_system_profile_name.clone())
            .await?,
        get_measurement_profile_attrs_for_profile_id(txn, system_profile_id).await?,
    )
}

/// rename_for_name renames a MeasurementSystemProfile based on its name.
pub async fn rename_for_name(
    txn: &mut PgConnection,
    system_profile_name: String,
    new_system_profile_name: String,
) -> DatabaseResult<MeasurementSystemProfile> {
    let info = rename_profile_for_profile_name(
        txn,
        system_profile_name.clone(),
        new_system_profile_name.clone(),
    )
    .await?;
    let attrs = get_measurement_profile_attrs_for_profile_id(txn, info.profile_id).await?;
    from_info_and_attrs(info, attrs)
}

/// `get_all` returns all profiles and their attributes from one database snapshot.
/// Profiles without attributes have an empty `attrs`; neither list has a defined order.
pub async fn get_all(db: impl DbReader<'_>) -> DatabaseResult<Vec<MeasurementSystemProfile>> {
    get_all_profiles(db).await
}

/// get_machines gets a list of all MachineIds for a given
/// system measurement profile.
pub async fn get_machines(
    profile: &MeasurementSystemProfile,
    conn: impl DbReader<'_>,
) -> DatabaseResult<Vec<MachineId>> {
    get_machines_for_profile_id(conn, profile.profile_id).await
}

/// An absent topology or missing DMI data cannot identify a hardware profile.
pub(super) async fn match_topology(
    txn: &mut crate::Transaction<'_>,
    topology: Option<super::machine::CandidateMachineRecord>,
) -> DatabaseResult<Option<MeasurementSystemProfileId>> {
    let Some(attrs) = topology.and_then(|record| record.dmi_attributes()) else {
        return Ok(None);
    };
    let attrs = super::interface::common::filter_machine_discovery_attrs(&attrs)?;
    match_profile(txn, &attrs).await
}

/// Reads the catalogue once and returns the ID of the most specific profile
/// whose key/value pairs are a subset of `attrs`. No match returns `None`.
/// Different profiles can match equally many pairs; a tie for first is an error.
pub(super) async fn match_profile(
    db: impl DbReader<'_>,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<Option<MeasurementSystemProfileId>> {
    // Get all profiles, and figure out which one intersects
    // with the provided attrs. After that, we'll attempt to find the
    // most specific match (if there are multiple matches).
    let mut all_profiles = get_all_profiles(db).await?;

    let match_attempts: DatabaseResult<Vec<MeasurementSystemProfile>> = all_profiles
        .drain(..)
        .filter_map(|profile| match intersects_with(&profile, attrs) {
            Ok(true) => Some(Ok(profile)),
            Ok(false) => None,
            Err(e) => Some(Err(e)),
        })
        .collect();

    let mut matching = match match_attempts {
        Ok(matched) => matched,
        Err(e) => return Err(e),
    };

    if matching.is_empty() {
        return Ok(None);
    } else if matching.len() == 1 {
        return Ok(Some(matching[0].profile_id));
    }

    // A tie for the largest matching attribute set has no unique winner.
    matching.sort_by_key(|b| std::cmp::Reverse(b.attrs.len()));
    if matching[0].attrs.len() == matching[1].attrs.len() {
        return Err(DatabaseError::internal(String::from(
            "cannot determine most specific profile match",
        )));
    }

    Ok(Some(matching[0].profile_id))
}

/// create_measurement_profile creates a new measurement profile
/// and corresponding measurement profile attributes. The transaction
/// is created here, and is used for corresponding insert statements
/// into both the measurement_system_profiles and measurement_system_profiles_attrs
/// tables.
pub async fn create_measurement_profile(
    txn: &mut crate::Transaction<'_>,
    profile_name: String,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<MeasurementSystemProfile> {
    // Acquire an advisory lock (automatically released at the end of the txn),
    // whose hash key is generated by the attrs, ensuring that a duplicate
    // profile cannot be created during this time.
    acquire_advisory_txn_lock(txn, &attr_map_to_string(attrs)).await?;
    create_measurement_profile_locked(txn, profile_name, attrs).await
}

async fn create_measurement_profile_locked(
    txn: &mut crate::Transaction<'_>,
    profile_name: String,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<MeasurementSystemProfile> {
    if let Some(existing) = load_from_attrs(txn, attrs).await? {
        return Err(DatabaseError::AlreadyFoundError {
            kind: "MeasurementSystemProfile",
            id: existing.profile_id.to_string(),
        });
    }

    let info = insert_measurement_profile_record(txn, profile_name.clone())
        .await
        .map_err(|sqlx_err| {
            let is_db_err = sqlx_err.as_database_error();
            match is_db_err {
                Some(db_err) => match db_err.kind() {
                    sqlx::error::ErrorKind::UniqueViolation => DatabaseError::AlreadyFoundError {
                        kind: "MeasurementSystemProfile",
                        id: profile_name.clone(),
                    },
                    sqlx::error::ErrorKind::NotNullViolation => DatabaseError::internal(format!(
                        "system profile missing not null value: {} (msg: {})",
                        profile_name, db_err
                    )),
                    _ => DatabaseError::new("MeasurementSystemProfile.new db_err", sqlx_err),
                },
                None => DatabaseError::new("MeasurementSystemProfile.new sqlx_err", sqlx_err),
            }
        })?;

    let attrs = insert_measurement_profile_attr_records(txn, info.profile_id, attrs).await?;
    Ok(MeasurementSystemProfile {
        profile_id: info.profile_id,
        name: info.name,
        ts: info.ts,
        attrs,
    })
}

/// Implements [`load_from_id`], fetching attributes only after finding the profile.
pub async fn get_measurement_profile_by_id<DB: AsDbReader>(
    conn: &mut DB,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<MeasurementSystemProfile> {
    match get_measurement_profile_record_by_id(conn.as_db_reader(), profile_id).await? {
        Some(info) => {
            let attrs =
                get_measurement_profile_attrs_for_profile_id(conn.as_db_reader(), info.profile_id)
                    .await?;
            Ok(MeasurementSystemProfile {
                profile_id: info.profile_id,
                name: info.name,
                ts: info.ts,
                attrs,
            })
        }
        None => Err(DatabaseError::NotFoundError {
            kind: "MeasurementSystemProfile",
            id: profile_id.to_string(),
        }),
    }
}

/// Implements [`load_from_name`], fetching attributes only after finding the profile.
pub async fn get_measurement_profile_by_name<DB: AsDbReader>(
    conn: &mut DB,
    name: String,
) -> DatabaseResult<MeasurementSystemProfile> {
    match get_measurement_profile_record_by_name(conn.as_db_reader(), name.clone()).await? {
        Some(info) => {
            let attrs =
                get_measurement_profile_attrs_for_profile_id(conn.as_db_reader(), info.profile_id)
                    .await?;
            Ok(MeasurementSystemProfile {
                profile_id: info.profile_id,
                name: info.name,
                ts: info.ts,
                attrs,
            })
        }
        None => Err(DatabaseError::NotFoundError {
            kind: "MeasurementSystemProfile",
            id: name.clone(),
        }),
    }
}

/// delete_profile_for_id deletes a complete profile, including
/// its attributes, by ID. It returns the deleted profile for display.
pub async fn delete_profile_for_id(
    txn: &mut PgConnection,
    profile_id: MeasurementSystemProfileId,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    let attrs = delete_profile_attr_records_for_id(txn, profile_id).await?;
    match delete_profile_record_for_id(txn, profile_id).await? {
        Some(info) => Ok(Some(MeasurementSystemProfile {
            name: info.name,
            profile_id: info.profile_id,
            ts: info.ts,
            attrs,
        })),
        None => Ok(None),
    }
}

/// delete_profile_for_name deletes a complete profile, including
/// its attributes, by name. It returns the deleted profile for display.
pub async fn delete_profile_for_name(
    txn: &mut PgConnection,
    name: String,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    let profile = load_from_name(txn, name).await?;
    delete_profile_for_id(txn, profile.profile_id).await
}

/// `get_all_profiles` loads the same complete profiles as [`get_all`] in one statement.
pub async fn get_all_profiles(
    db: impl DbReader<'_>,
) -> DatabaseResult<Vec<MeasurementSystemProfile>> {
    get_all_measurement_profiles(db).await
}

/// attr_map_to_string takes a hashmap of attribute key/val
/// and turns them into a consistent string sorted by key,
/// with k:v, separated by commas.
fn attr_map_to_string(attr_map: &HashMap<String, String>) -> String {
    let mut attr_tuples = attr_map.iter().collect::<Vec<_>>();
    attr_tuples.sort_by_key(|&(key, _)| key);
    attr_tuples
        .into_iter()
        .format_with(",", |(key, val), f| f(&format_args!("{key}:{val}")))
        .to_string()
}

/// attr_records_to_string returns a consistent (sorted by key)
/// string of the attributes, paired by a colon, separated by a comma.
pub fn attr_records_to_string(profile: &MeasurementSystemProfile) -> String {
    let attr_map: HashMap<String, String> = profile
        .attrs
        .iter()
        .map(|attr_record| (attr_record.key.clone(), attr_record.value.clone()))
        .collect();
    attr_map_to_string(&attr_map)
}

/// Hydrates the most specific matching profile. Returns `None` for no match,
/// or an error if multiple profiles tie for the largest matching attribute set.
pub async fn match_from_attrs<DB: AsDbReader>(
    conn: &mut DB,
    attrs: &HashMap<String, String>,
) -> DatabaseResult<Option<MeasurementSystemProfile>> {
    match match_profile(conn.as_db_reader(), attrs).await? {
        Some(info) => Ok(Some(load_from_id(conn, info).await?)),
        None => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr;

    use carbide_uuid::measured_boot::MeasurementSystemProfileAttrId;
    use chrono::Utc;

    use super::*;

    #[test]
    // test_attr_map_to_string makes sure attr_map_to_string works
    // as expected for creating a MeasurementSystemProfile.
    fn test_attr_map_to_string() {
        let mut attr_map = HashMap::new();
        attr_map.insert(String::from("dog"), String::from("woof"));
        attr_map.insert(String::from("emu"), String::from("boofboof"));
        attr_map.insert(String::from("cat"), String::from("meow"));
        let result = attr_map_to_string(&attr_map);
        assert_eq!(result, "cat:meow,dog:woof,emu:boofboof");
    }

    #[test]
    // test_attr_records_to_string makes sure attr_records_to_string works
    // as expected on a MeasurementSystemProfile.
    fn test_attr_records_to_string() {
        let profile = MeasurementSystemProfile {
            profile_id: MeasurementSystemProfileId::from_str(
                "45601234-abcd-1010-3210-2468ea0c0100",
            )
            .unwrap(),
            name: String::from("my_profile"),
            ts: Utc::now(),
            attrs: vec![
                MeasurementSystemProfileAttrRecord {
                    attribute_id: MeasurementSystemProfileAttrId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0101",
                    )
                    .unwrap(),
                    profile_id: MeasurementSystemProfileId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0100",
                    )
                    .unwrap(),
                    key: String::from("dog"),
                    value: String::from("woof"),
                    ts: Utc::now(),
                },
                MeasurementSystemProfileAttrRecord {
                    attribute_id: MeasurementSystemProfileAttrId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0102",
                    )
                    .unwrap(),
                    profile_id: MeasurementSystemProfileId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0100",
                    )
                    .unwrap(),
                    key: String::from("emu"),
                    value: String::from("boofboof"),
                    ts: Utc::now(),
                },
                MeasurementSystemProfileAttrRecord {
                    attribute_id: MeasurementSystemProfileAttrId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0103",
                    )
                    .unwrap(),
                    profile_id: MeasurementSystemProfileId::from_str(
                        "45601234-abcd-1010-3210-2468ea0c0100",
                    )
                    .unwrap(),
                    key: String::from("cat"),
                    value: String::from("meow"),
                    ts: Utc::now(),
                },
            ],
        };

        let result = attr_records_to_string(&profile);
        assert_eq!(result, "cat:meow,dog:woof,emu:boofboof");
    }
}
