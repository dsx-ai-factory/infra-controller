/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! NVOS and firmware consistency across the switches of a Ready Domain.
//!
//! The switches of a Domain are expected to run the same NVOS and firmware.
//! Each check reads every member switch's inventory from the backend in one
//! call and groups the switches by their exact name-to-version map. More than
//! one group raises an `NvlinkDomainFirmwareMismatch` alert on every member rack.
//!
//! A switch whose inventory could not be read, or that reports no `NVOS`
//! entry, is unverified: it is never counted as matching and never raises an
//! alert on its own. A Domain where no switch reports NVOS raises nothing.
//! Unverified switches also cannot prove recovery, so an alert stays until
//! every switch reports NVOS, all agree, and none is unverified.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fmt::Write;
use std::sync::{LazyLock, Mutex, PoisonError};
use std::time::{Duration, Instant};

use carbide_rack::firmware_update::load_switch_firmware_device_info;
use carbide_uuid::nvlink::NvLinkDomainId;
use carbide_uuid::rack::RackId;
use carbide_uuid::switch::SwitchId;
use component_manager::firmware_inventory::{FirmwareInventoryEntry, FirmwareReadError};
use component_manager::nv_switch_manager::SwitchEndpoint;
use db::nvlink_domain::members::{self, NvLinkDomainTray, ResolvedNvLinkDomainMember};
use health_report::{
    HealthAlertClassification, HealthProbeAlert, HealthProbeId, HealthReport, HealthReportApplyMode,
};
use model::nvlink_domain::{NvLinkDomainMemberType, NvLinkDomainSnapshot};
use sqlx::PgConnection;

use crate::NvLinkDomainStateHandlerServices;
use crate::fabric_manager::switch_endpoint_from_firmware_device;

/// Merge source of the report this check stores on each member rack.
const SOURCE: &str = "nvlink-domain-firmware";

/// Inventory name under which the backend reports the switch operating system.
const NVOS: &str = "NVOS";

/// Minimum time between inventory reads for one Domain. Each read reaches every
/// member switch through the backend, so it must not run on every iteration.
const CHECK_INTERVAL: Duration = Duration::from_secs(300);

/// Domains checked by this replica and when. A replica that takes over starts
/// from nothing and checks at once; the stored alerts are unaffected.
static LAST_CHECKED: LazyLock<Mutex<HashMap<NvLinkDomainId, Instant>>> =
    LazyLock::new(Mutex::default);

/// What one switch's inventory established.
#[derive(Clone, Debug, PartialEq, Eq)]
enum Evidence {
    /// Every name the switch reports with its version, including `NVOS`.
    Versions(BTreeMap<String, String>),
    /// The inventory was read but has no `NVOS` entry.
    NoNvos,
    /// The node was missing or failed, or a member was unreadable or ambiguous.
    Unreadable,
}

/// One member switch and what its inventory established.
#[derive(Clone, Debug)]
struct SwitchEvidence {
    switch_id: String,
    evidence: Evidence,
}

/// What a check does to the Domain's alert.
#[derive(Debug, PartialEq, Eq)]
enum Decision {
    /// Switches that report NVOS disagree.
    Alert(HealthProbeAlert),
    /// Every switch reports NVOS, all agree, and none is unverified.
    Clear,
    /// The evidence neither shows a mismatch nor proves recovery.
    Keep,
}

/// What a write does to the Domain's alert on the racks that are members.
enum MemberAlert {
    /// Set the alert.
    Set(HealthProbeAlert),
    /// Remove the alert.
    Remove,
    /// Leave whatever is stored.
    Unchanged,
}

/// The discovered switches of each member rack, and a label for every declared
/// switch position that has no tray.
fn declared_switches(
    resolved: Vec<ResolvedNvLinkDomainMember>,
) -> (BTreeMap<RackId, BTreeSet<SwitchId>>, Vec<String>) {
    let mut switches = BTreeMap::<RackId, BTreeSet<SwitchId>>::new();
    let mut undiscovered = Vec::new();
    for member in resolved {
        match member.tray {
            Some(NvLinkDomainTray::Switch { switch_id, .. }) => {
                switches
                    .entry(member.rack_id)
                    .or_default()
                    .insert(switch_id);
            }
            None if member.member.component_type == NvLinkDomainMemberType::Switch => {
                undiscovered.push(format!(
                    "{}/slot-{} (no switch)",
                    member.rack_id, member.member.slot_index
                ));
                switches.entry(member.rack_id).or_default();
            }
            _ => {
                switches.entry(member.rack_id).or_default();
            }
        }
    }
    (switches, undiscovered)
}

fn alert_target(domain_id: &NvLinkDomainId) -> String {
    format!("nvlink-domain/{domain_id}")
}

/// Matches names exactly. A name reported twice with different versions, an
/// unreadable member, or an `NVOS` entry without a version leaves the switch
/// unverified. Other entries without a name or version cannot be matched and
/// are ignored.
fn evidence_from_inventory(
    inventory: &Result<Vec<FirmwareInventoryEntry>, FirmwareReadError>,
) -> Evidence {
    let Ok(entries) = inventory else {
        return Evidence::Unreadable;
    };
    let mut versions = BTreeMap::<String, String>::new();
    for entry in entries {
        let Ok(component) = &entry.firmware else {
            return Evidence::Unreadable;
        };
        let Some(name) = component.name.as_deref() else {
            continue;
        };
        // Trim only to detect a blank version; keep the reported value as is, so
        // "1" and "1 " stay distinct.
        let version = component
            .version
            .as_deref()
            .filter(|version| !version.trim().is_empty());
        let Some(version) = version else {
            if name == NVOS {
                return Evidence::Unreadable;
            }
            continue;
        };
        if versions
            .insert(name.to_string(), version.to_string())
            .is_some_and(|earlier| earlier != version)
        {
            return Evidence::Unreadable;
        }
    }
    if versions.contains_key(NVOS) {
        Evidence::Versions(versions)
    } else {
        Evidence::NoNvos
    }
}

fn decide(domain_id: &NvLinkDomainId, switches: &[SwitchEvidence]) -> Decision {
    let mut groups = BTreeMap::<&BTreeMap<String, String>, Vec<&str>>::new();
    let mut unverified = Vec::<&str>::new();
    let mut unreadable = false;
    let mut no_nvos = false;
    for switch in switches {
        match &switch.evidence {
            Evidence::Versions(versions) => groups
                .entry(versions)
                .or_default()
                .push(switch.switch_id.as_str()),
            Evidence::NoNvos => {
                no_nvos = true;
                unverified.push(switch.switch_id.as_str());
            }
            Evidence::Unreadable => {
                unreadable = true;
                unverified.push(switch.switch_id.as_str());
            }
        }
    }
    if groups.len() < 2 {
        // A switch that is unreadable or reports no NVOS proves nothing, so it
        // never clears an alert, whatever the other switches report.
        let blocks_clear = unreadable || no_nvos;
        return if blocks_clear {
            Decision::Keep
        } else {
            Decision::Clear
        };
    }

    let names = groups
        .keys()
        .flat_map(|versions| versions.keys())
        .collect::<BTreeSet<_>>();
    let differing = names
        .into_iter()
        .filter(|name| {
            groups
                .keys()
                .map(|versions| versions.get(*name))
                .collect::<BTreeSet<_>>()
                .len()
                > 1
        })
        .collect::<Vec<_>>();
    let mut message = format!("Switches in NVLink domain {domain_id} report different versions: ");
    for (index, (versions, switch_ids)) in groups.iter().enumerate() {
        if index != 0 {
            message.push_str("; ");
        }
        let label = differing
            .iter()
            .map(|name| {
                format!(
                    "{name}={}",
                    versions.get(*name).map_or("absent", String::as_str)
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        write!(message, "{label} [{}]", switch_ids.join(", "))
            .expect("writing to a String cannot fail");
    }
    if !unverified.is_empty() {
        write!(
            message,
            "; unverified and not compared: [{}]",
            unverified.join(", ")
        )
        .expect("writing to a String cannot fail");
    }
    Decision::Alert(HealthProbeAlert {
        id: HealthProbeId::nvlink_domain_firmware_mismatch(),
        target: Some(alert_target(domain_id)),
        in_alert_since: None,
        message,
        tenant_message: None,
        classifications: vec![HealthAlertClassification::hardware()],
    })
}

/// Whether this replica should check the Domain now.
fn due(domain_id: &NvLinkDomainId) -> bool {
    let last_checked = LAST_CHECKED.lock().unwrap_or_else(PoisonError::into_inner);
    !matches!(
        last_checked.get(domain_id),
        Some(at) if at.elapsed() < CHECK_INTERVAL
    )
}

/// Records a completed check, so a failed one is retried on the next iteration.
fn mark_checked(domain_id: &NvLinkDomainId) {
    LAST_CHECKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .insert(domain_id.clone(), Instant::now());
}

/// Forgets a deleted Domain's throttle entry.
fn forget(domain_id: &NvLinkDomainId) {
    LAST_CHECKED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(domain_id);
}

/// Checks a Ready Domain's switches and updates its alert on the member racks.
///
/// This calls the backend, so the caller must not hold the Domain row lock.
/// Failures are logged and leave the stored alerts as they are; the next check
/// retries.
pub(crate) async fn observe(
    state: &NvLinkDomainSnapshot,
    services: &NvLinkDomainStateHandlerServices,
) {
    let domain_id = &state.domain.id;
    if !due(domain_id) {
        return;
    }
    match check(state, services).await {
        // A check that ran but could not read some switches, such as a failed
        // inventory call, still counts as completed and waits for the next
        // interval. Only an outright error is retried on the next iteration.
        Ok(()) => mark_checked(domain_id),
        Err(error) => tracing::warn!(
            domain_id = %domain_id,
            %error,
            "NVLink domain firmware consistency check failed",
        ),
    }
}

/// Endpoints of the given member switches, each loaded on its own. A switch
/// whose endpoint or credentials cannot be loaded is left out and stays
/// unverified; it never stops the others from being read.
async fn member_endpoints<'a>(
    services: &NvLinkDomainStateHandlerServices,
    domain_id: &NvLinkDomainId,
    switch_ids: impl IntoIterator<Item = &'a SwitchId>,
) -> Vec<(String, SwitchEndpoint)> {
    let mut endpoints = Vec::new();
    for switch_id in switch_ids {
        let endpoint = load_switch_firmware_device_info(
            &services.db_pool,
            services.credential_manager.as_ref(),
            switch_id,
        )
        .await
        .map_err(|e| e.to_string())
        .and_then(|device| switch_endpoint_from_firmware_device(&device));
        match endpoint {
            Ok(endpoint) => endpoints.push((switch_id.to_string(), endpoint)),
            Err(cause) => tracing::warn!(
                %domain_id,
                %switch_id,
                %cause,
                "Switch cannot be read for NVLink domain firmware consistency",
            ),
        }
    }
    endpoints
}

async fn check(
    state: &NvLinkDomainSnapshot,
    services: &NvLinkDomainStateHandlerServices,
) -> Result<(), String> {
    let Some(component_manager) = &services.component_manager else {
        return Ok(());
    };
    if component_manager
        .nv_switch
        .firmware_inventory_source()
        .is_none()
    {
        return Ok(());
    }

    let mut conn = services
        .db_pool
        .acquire()
        .await
        .map_err(|e| format!("failed to acquire database connection: {e}"))?;
    let resolved = members::resolve_domain_members(&mut *conn, &state.domain)
        .await
        .map_err(|e| format!("failed to resolve domain members: {e}"))?;
    drop(conn);
    let (switches, undiscovered) = declared_switches(resolved);
    if switches.is_empty() && undiscovered.is_empty() {
        // No members is not evidence of consistency; leave the alerts alone.
        tracing::warn!(
            domain_id = %state.domain.id,
            "NVLink domain resolved no members; firmware consistency not evaluated",
        );
        return Ok(());
    }

    // A switch that cannot be addressed stays unreadable, and so does a
    // declared position with no switch, so that removing a mismatching switch
    // cannot make the rest look consistent.
    let mut evidence = BTreeMap::<String, Evidence>::new();
    for position in undiscovered {
        evidence.insert(position, Evidence::Unreadable);
    }
    for switch_id in switches.values().flatten() {
        evidence.insert(switch_id.to_string(), Evidence::Unreadable);
    }
    let (endpoint_switches, endpoints): (Vec<_>, Vec<_>) =
        member_endpoints(services, &state.domain.id, switches.values().flatten())
            .await
            .into_iter()
            .unzip();

    if !endpoints.is_empty() {
        match component_manager
            .nv_switch
            .get_firmware_inventory(&endpoints)
            .await
        {
            Ok(results) if results.len() == endpoints.len() => {
                for (switch_id, result) in endpoint_switches.into_iter().zip(&results) {
                    evidence.insert(switch_id, evidence_from_inventory(&result.inventory));
                }
            }
            Ok(results) => tracing::warn!(
                domain_id = %state.domain.id,
                requested = endpoints.len(),
                returned = results.len(),
                "Switch firmware inventory returned a different number of results",
            ),
            Err(error) => tracing::warn!(
                domain_id = %state.domain.id,
                %error,
                "Switch firmware inventory read failed",
            ),
        }
    }

    let evidence = evidence
        .into_iter()
        .map(|(switch_id, evidence)| SwitchEvidence {
            switch_id,
            evidence,
        })
        .collect::<Vec<_>>();
    let decision = decide(&state.domain.id, &evidence);
    apply(
        services,
        &state.domain.id,
        switches.keys().cloned().collect(),
        decision,
    )
    .await
}

/// Applies a check's decision to the member racks in one transaction.
async fn apply(
    services: &NvLinkDomainStateHandlerServices,
    domain_id: &NvLinkDomainId,
    rack_ids: Vec<RackId>,
    decision: Decision,
) -> Result<(), String> {
    // Even when the evidence changes nothing, racks that left the Domain must
    // lose its alert.
    let desired = match decision {
        Decision::Keep => MemberAlert::Unchanged,
        Decision::Alert(alert) => MemberAlert::Set(alert),
        Decision::Clear => MemberAlert::Remove,
    };
    let mut txn = db::Transaction::begin(&services.db_pool)
        .await
        .map_err(|e| format!("failed to begin transaction: {e}"))?;
    write_alert(&mut txn, domain_id, &rack_ids, desired).await?;
    txn.commit()
        .await
        .map_err(|e| format!("failed to commit rack health: {e}"))
}

/// Removes every alert of a deleted Domain from the racks that carry it.
pub(crate) async fn clear(
    txn: &mut PgConnection,
    domain_id: &NvLinkDomainId,
) -> Result<(), String> {
    write_alert(txn, domain_id, &[], MemberAlert::Remove).await?;
    forget(domain_id);
    Ok(())
}

/// Applies `desired` to the Domain's alert on `member_racks` and removes it from
/// every other rack that still carries it, such as one dropped from the Domain.
/// Alerts of other Domains in the same report are kept.
///
/// Every affected rack is locked, in a fixed order, before its report is read.
/// Two Domains sharing a rack therefore apply one after the other, each on the
/// report the other left, and cannot overwrite each other's alert.
async fn write_alert(
    txn: &mut PgConnection,
    domain_id: &NvLinkDomainId,
    member_racks: &[RackId],
    desired: MemberAlert,
) -> Result<(), String> {
    let target = alert_target(domain_id);
    let holders = db::rack::find_ids_with_health_report_merge_source(&mut *txn, SOURCE)
        .await
        .map_err(|e| format!("failed to find racks carrying the alert: {e}"))?;
    let affected = member_racks
        .iter()
        .chain(&holders)
        .cloned()
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect::<Vec<_>>();
    let mut live = Vec::with_capacity(affected.len());
    for rack_id in affected {
        if db::rack::lock_for_update(txn, &rack_id)
            .await
            .map_err(|e| format!("failed to lock rack {rack_id}: {e}"))?
        {
            live.push(rack_id);
        }
    }
    let racks = db::rack::find_by(
        &mut *txn,
        db::ObjectColumnFilter::List(db::rack::IdColumn, &live),
    )
    .await
    .map_err(|e| format!("failed to load racks: {e}"))?;
    for rack in &racks {
        let is_member = member_racks.contains(&rack.id);
        if is_member && matches!(desired, MemberAlert::Unchanged) {
            continue;
        }
        let previous = rack.health_reports.merges.get(SOURCE);
        let mut alerts = previous
            .into_iter()
            .flat_map(|report| &report.alerts)
            .filter(|alert| alert.target.as_deref() != Some(target.as_str()))
            .cloned()
            .collect::<Vec<_>>();
        if let (true, MemberAlert::Set(alert)) = (is_member, &desired) {
            alerts.push(alert.clone());
        }
        let write = if alerts.is_empty() {
            if previous.is_none() {
                continue;
            }
            db::rack::remove_health_report(txn, &rack.id, HealthReportApplyMode::Merge, SOURCE)
                .await
        } else {
            let mut report = HealthReport {
                source: SOURCE.to_string(),
                observed_at: Some(chrono::Utc::now()),
                triggered_by: None,
                successes: Vec::new(),
                alerts,
            };
            report.update_in_alert_since(previous);
            if previous.is_some_and(|previous| previous.alerts == report.alerts) {
                continue;
            }
            db::rack::insert_health_report(txn, &rack.id, HealthReportApplyMode::Merge, &report)
                .await
        };
        write.map_err(|e| format!("failed to update health of rack {}: {e}", rack.id))?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use carbide_test_support::{Check, check_values};
    use component_manager::firmware_inventory::FirmwareComponent;
    use db::db_read::PgPoolReader;
    use model::nvlink_domain::NvLinkDomainMember;

    use super::*;

    fn domain() -> NvLinkDomainId {
        NvLinkDomainId::new("domain-a".to_string())
    }

    fn member(name: Option<&str>, version: Option<&str>) -> FirmwareInventoryEntry {
        FirmwareInventoryEntry {
            inventory_id: None,
            firmware: Ok(FirmwareComponent {
                id: None,
                resource_uri: None,
                name: name.map(str::to_string),
                update_target: None,
                description: None,
                version: version.map(str::to_string),
                release_date: None,
            }),
        }
    }

    fn versions(entries: &[(&str, &str)]) -> Evidence {
        Evidence::Versions(
            entries
                .iter()
                .map(|(name, version)| (name.to_string(), version.to_string()))
                .collect(),
        )
    }

    fn switch(id: &str, evidence: Evidence) -> SwitchEvidence {
        SwitchEvidence {
            switch_id: id.to_string(),
            evidence,
        }
    }

    #[test]
    fn reads_versions_by_exact_name() {
        check_values(
            [
                Check {
                    scenario: "NVOS and firmware are kept by name",
                    input: Ok(vec![
                        member(Some("NVOS"), Some("nvos-25.02.4440")),
                        member(Some("BMC"), Some("88.1")),
                    ]),
                    expect: versions(&[("NVOS", "nvos-25.02.4440"), ("BMC", "88.1")]),
                },
                Check {
                    scenario: "name case must match exactly",
                    input: Ok(vec![member(Some("nvos"), Some("1"))]),
                    expect: Evidence::NoNvos,
                },
                Check {
                    scenario: "no NVOS entry",
                    input: Ok(vec![member(Some("BMC"), Some("88.1"))]),
                    expect: Evidence::NoNvos,
                },
                Check {
                    scenario: "empty inventory has no NVOS",
                    input: Ok(vec![]),
                    expect: Evidence::NoNvos,
                },
                Check {
                    scenario: "NVOS without a version is unreadable",
                    input: Ok(vec![member(Some("NVOS"), Some(" "))]),
                    expect: Evidence::Unreadable,
                },
                Check {
                    scenario: "other entries without a version are ignored",
                    input: Ok(vec![
                        member(Some("NVOS"), Some("1")),
                        member(Some("CPLD"), None),
                        member(None, Some("9")),
                    ]),
                    expect: versions(&[("NVOS", "1")]),
                },
                Check {
                    scenario: "versions are kept as reported, whitespace included",
                    input: Ok(vec![member(Some("NVOS"), Some("1 "))]),
                    expect: versions(&[("NVOS", "1 ")]),
                },
                Check {
                    scenario: "repeated name with the same version",
                    input: Ok(vec![
                        member(Some("NVOS"), Some("1")),
                        member(Some("NVOS"), Some("1")),
                    ]),
                    expect: versions(&[("NVOS", "1")]),
                },
                Check {
                    scenario: "repeated name with different versions",
                    input: Ok(vec![
                        member(Some("NVOS"), Some("1")),
                        member(Some("NVOS"), Some("2")),
                    ]),
                    expect: Evidence::Unreadable,
                },
                Check {
                    scenario: "unreadable member",
                    input: Ok(vec![
                        member(Some("NVOS"), Some("1")),
                        FirmwareInventoryEntry {
                            inventory_id: None,
                            firmware: Err(FirmwareReadError::ReadFailed),
                        },
                    ]),
                    expect: Evidence::Unreadable,
                },
                Check {
                    scenario: "failed node",
                    input: Err(FirmwareReadError::ReadFailed),
                    expect: Evidence::Unreadable,
                },
            ],
            |inventory| evidence_from_inventory(&inventory),
        );
    }

    fn outcome(decision: Decision) -> (&'static str, Option<String>) {
        match decision {
            Decision::Alert(alert) => ("alert", Some(alert.message)),
            Decision::Clear => ("clear", None),
            Decision::Keep => ("keep", None),
        }
    }

    #[test]
    fn decides_from_switch_evidence() {
        let nvos = |version| versions(&[("NVOS", version), ("BMC", "88.1")]);
        check_values(
            [
                Check {
                    scenario: "all switches agree",
                    input: vec![switch("a", nvos("1")), switch("b", nvos("1"))],
                    expect: ("clear", None),
                },
                Check {
                    scenario: "NVOS differs",
                    input: vec![switch("a", nvos("1")), switch("b", nvos("2"))],
                    expect: (
                        "alert",
                        Some(
                            "Switches in NVLink domain domain-a report different versions: \
                             NVOS=1 [a]; NVOS=2 [b]"
                                .to_string(),
                        ),
                    ),
                },
                Check {
                    scenario: "only differing names are listed, absent included",
                    input: vec![
                        switch("a", versions(&[("NVOS", "1"), ("BMC", "88.1")])),
                        switch("b", versions(&[("NVOS", "1")])),
                    ],
                    expect: (
                        "alert",
                        Some(
                            "Switches in NVLink domain domain-a report different versions: \
                             BMC=88.1 [a]; BMC=absent [b]"
                                .to_string(),
                        ),
                    ),
                },
                Check {
                    scenario: "unverified switches are listed but not compared",
                    input: vec![
                        switch("a", nvos("1")),
                        switch("b", nvos("2")),
                        switch("c", Evidence::Unreadable),
                        switch("d", Evidence::NoNvos),
                    ],
                    expect: (
                        "alert",
                        Some(
                            "Switches in NVLink domain domain-a report different versions: \
                             NVOS=1 [a]; NVOS=2 [b]; unverified and not compared: [c, d]"
                                .to_string(),
                        ),
                    ),
                },
                Check {
                    scenario: "no switch reports NVOS raises nothing and clears nothing",
                    input: vec![switch("a", Evidence::NoNvos), switch("b", Evidence::NoNvos)],
                    expect: ("keep", None),
                },
                Check {
                    scenario: "a switch without NVOS is not a match for the others",
                    input: vec![switch("a", nvos("1")), switch("b", Evidence::NoNvos)],
                    expect: ("keep", None),
                },
                Check {
                    scenario: "an unreadable switch cannot prove agreement",
                    input: vec![switch("a", nvos("1")), switch("b", Evidence::Unreadable)],
                    expect: ("keep", None),
                },
                Check {
                    scenario: "every switch unreadable",
                    input: vec![
                        switch("a", Evidence::Unreadable),
                        switch("b", Evidence::Unreadable),
                    ],
                    expect: ("keep", None),
                },
                Check {
                    scenario: "no switches",
                    input: vec![],
                    expect: ("clear", None),
                },
            ],
            |switches| outcome(decide(&domain(), &switches)),
        );
    }

    fn domain_alert(domain_id: &NvLinkDomainId) -> HealthProbeAlert {
        HealthProbeAlert {
            id: HealthProbeId::nvlink_domain_firmware_mismatch(),
            target: Some(alert_target(domain_id)),
            in_alert_since: None,
            message: "mismatch".to_string(),
            tenant_message: None,
            classifications: vec![HealthAlertClassification::hardware()],
        }
    }

    /// The alert targets stored on a rack by this check, in stored order.
    async fn stored_targets(pool: &sqlx::PgPool, rack_id: &str) -> Option<Vec<String>> {
        let ids = [rack_id.parse::<RackId>().unwrap()];
        let racks = db::rack::find_by(
            &mut PgPoolReader::from(pool.clone()),
            db::ObjectColumnFilter::List(db::rack::IdColumn, &ids),
        )
        .await
        .unwrap();
        racks[0].health_reports.merges.get(SOURCE).map(|report| {
            report
                .alerts
                .iter()
                .filter_map(|alert| alert.target.clone())
                .collect()
        })
    }

    #[carbide_macros::sqlx_test]
    async fn rack_alerts_follow_each_domain_independently(pool: sqlx::PgPool) {
        sqlx::query("INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b')")
            .execute(&pool)
            .await
            .unwrap();
        let services = crate::tests::test_services(pool.clone());
        let racks = |ids: &[&str]| ids.iter().map(|id| id.parse().unwrap()).collect::<Vec<_>>();
        let first = NvLinkDomainId::new("domain-1".to_string());
        let second = NvLinkDomainId::new("domain-2".to_string());
        let target = |domain: &NvLinkDomainId| alert_target(domain);

        apply(
            &services,
            &first,
            racks(&["rack-a", "rack-b"]),
            Decision::Alert(domain_alert(&first)),
        )
        .await
        .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![target(&first)])
        );
        assert_eq!(
            stored_targets(&pool, "rack-b").await,
            Some(vec![target(&first)])
        );

        // A second Domain on rack-a adds its alert beside the first.
        apply(
            &services,
            &second,
            racks(&["rack-a"]),
            Decision::Alert(domain_alert(&second)),
        )
        .await
        .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![target(&first), target(&second)])
        );

        // Unverified evidence leaves every alert in place.
        apply(
            &services,
            &first,
            racks(&["rack-a", "rack-b"]),
            Decision::Keep,
        )
        .await
        .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-b").await,
            Some(vec![target(&first)])
        );

        // Clearing the first Domain removes only its alert.
        apply(
            &services,
            &first,
            racks(&["rack-a", "rack-b"]),
            Decision::Clear,
        )
        .await
        .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![target(&second)])
        );
        assert_eq!(stored_targets(&pool, "rack-b").await, None);
    }

    #[carbide_macros::sqlx_test]
    async fn rack_leaving_the_domain_loses_its_alert(pool: sqlx::PgPool) {
        sqlx::query("INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b')")
            .execute(&pool)
            .await
            .unwrap();
        let services = crate::tests::test_services(pool.clone());
        let domain = NvLinkDomainId::new("domain-1".to_string());
        let racks = |ids: &[&str]| ids.iter().map(|id| id.parse().unwrap()).collect::<Vec<_>>();

        apply(
            &services,
            &domain,
            racks(&["rack-a", "rack-b"]),
            Decision::Alert(domain_alert(&domain)),
        )
        .await
        .unwrap();
        // rack-b is no longer a member; the next check must drop its alert.
        apply(
            &services,
            &domain,
            racks(&["rack-a"]),
            Decision::Alert(domain_alert(&domain)),
        )
        .await
        .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![alert_target(&domain)])
        );
        assert_eq!(stored_targets(&pool, "rack-b").await, None);
    }

    #[carbide_macros::sqlx_test]
    async fn unverified_evidence_still_drops_racks_that_left(pool: sqlx::PgPool) {
        sqlx::query("INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b')")
            .execute(&pool)
            .await
            .unwrap();
        let services = crate::tests::test_services(pool.clone());
        let domain = NvLinkDomainId::new("domain-1".to_string());
        let racks = |ids: &[&str]| ids.iter().map(|id| id.parse().unwrap()).collect::<Vec<_>>();
        apply(
            &services,
            &domain,
            racks(&["rack-a", "rack-b"]),
            Decision::Alert(domain_alert(&domain)),
        )
        .await
        .unwrap();

        apply(&services, &domain, racks(&["rack-a"]), Decision::Keep)
            .await
            .unwrap();
        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![alert_target(&domain)]),
            "a current member keeps its alert"
        );
        assert_eq!(
            stored_targets(&pool, "rack-b").await,
            None,
            "a rack that left loses it"
        );
    }

    #[carbide_macros::sqlx_test]
    async fn deleting_a_domain_removes_only_its_alerts(pool: sqlx::PgPool) {
        sqlx::query("INSERT INTO racks (id) VALUES ('rack-a'), ('rack-b')")
            .execute(&pool)
            .await
            .unwrap();
        let services = crate::tests::test_services(pool.clone());
        let deleted = NvLinkDomainId::new("domain-1".to_string());
        let other = NvLinkDomainId::new("domain-2".to_string());
        let racks = |ids: &[&str]| ids.iter().map(|id| id.parse().unwrap()).collect::<Vec<_>>();
        apply(
            &services,
            &deleted,
            racks(&["rack-a", "rack-b"]),
            Decision::Alert(domain_alert(&deleted)),
        )
        .await
        .unwrap();
        apply(
            &services,
            &other,
            racks(&["rack-a"]),
            Decision::Alert(domain_alert(&other)),
        )
        .await
        .unwrap();

        let mut txn = db::Transaction::begin(&pool).await.unwrap();
        clear(&mut txn, &deleted).await.unwrap();
        txn.commit().await.unwrap();

        assert_eq!(
            stored_targets(&pool, "rack-a").await,
            Some(vec![alert_target(&other)])
        );
        assert_eq!(stored_targets(&pool, "rack-b").await, None);
    }

    fn position(
        rack: &str,
        slot_index: u32,
        component_type: NvLinkDomainMemberType,
    ) -> ResolvedNvLinkDomainMember {
        ResolvedNvLinkDomainMember {
            member: NvLinkDomainMember {
                rack_index: 0,
                slot_index,
                component_type,
            },
            rack_id: rack.parse().unwrap(),
            tray: None,
        }
    }

    #[test]
    fn declared_switch_positions_without_a_tray_stay_unverified() {
        let (switches, undiscovered) = declared_switches(vec![
            position("rack-a", 3, NvLinkDomainMemberType::Switch),
            position("rack-a", 4, NvLinkDomainMemberType::Compute),
            position("rack-b", 1, NvLinkDomainMemberType::Switch),
        ]);
        assert_eq!(
            undiscovered,
            ["rack-a/slot-3 (no switch)", "rack-b/slot-1 (no switch)"],
            "an undiscovered compute position is not a switch"
        );
        assert_eq!(
            switches.keys().map(ToString::to_string).collect::<Vec<_>>(),
            ["rack-a", "rack-b"],
            "every member rack is kept so its alert can be written"
        );
        assert!(switches.values().all(BTreeSet::is_empty));

        // One remaining verified switch plus the missing position cannot clear.
        let remaining = SwitchEvidence {
            switch_id: "a".to_string(),
            evidence: versions(&[("NVOS", "1")]),
        };
        let missing = SwitchEvidence {
            switch_id: undiscovered[0].clone(),
            evidence: Evidence::Unreadable,
        };
        assert_eq!(decide(&domain(), &[remaining, missing]), Decision::Keep);
    }

    #[carbide_macros::sqlx_test]
    async fn unloadable_member_switches_do_not_stop_the_others(pool: sqlx::PgPool) {
        let services = crate::tests::test_services(pool);
        let switch_ids = [
            SwitchId::from(uuid::Uuid::new_v4()),
            SwitchId::from(uuid::Uuid::new_v4()),
        ];
        let endpoints = member_endpoints(&services, &domain(), &switch_ids).await;
        assert!(
            endpoints.is_empty(),
            "switches without endpoint info are left out, not an error"
        );
    }

    #[test]
    fn checks_each_domain_once_per_interval() {
        let id = NvLinkDomainId::new(uuid::Uuid::new_v4().to_string());
        assert!(due(&id), "first check runs");
        assert!(due(&id), "an attempt that did not complete is retried");
        mark_checked(&id);
        assert!(
            !due(&id),
            "a completed check within the interval is skipped"
        );
        forget(&id);
        assert!(due(&id), "a forgotten Domain is checked again");
        assert!(due(&NvLinkDomainId::new(uuid::Uuid::new_v4().to_string())));
    }
}
