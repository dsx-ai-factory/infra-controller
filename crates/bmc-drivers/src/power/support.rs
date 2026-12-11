/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Power mechanics shared by several vendor drivers.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bmc_platform::{DriverOutcome, OpCx, PlatformError, Power};
use nv_redfish::chassis::PowerSupply;
use nv_redfish::core::{ActionError, Bmc, EdmDateTimeOffset, FilterQuery};
use nv_redfish::resource::{PowerState, ResetType};
use time::OffsetDateTime;

use crate::power::standard::StandardPower;
use crate::resources::RedfishResourcesExt as _;

/// The log service in which a platform's BMC records restarts.
pub(super) enum RestartLog {
    /// The selected system's log service with this `Id`.
    System(&'static str),
    /// The selected manager's log service with this `Id`.
    Manager(&'static str),
}

/// When the newest entry of `log` whose message is one of `messages` was
/// created at or after `since`'s whole second, among the entries the BMC
/// returns for a `Created ge` filter at that second; `None` when none is.
/// `Unsupported` when the BMC does not expose `log`.
pub(super) async fn restart_logged_since<B: Bmc>(
    cx: &OpCx<'_, B>,
    log: RestartLog,
    messages: &[&str],
    since: SystemTime,
) -> Result<Option<SystemTime>, PlatformError> {
    let (services, id) = match log {
        RestartLog::System(id) => (cx.system().await?.log_services().await, id),
        RestartLog::Manager(id) => (cx.manager().await?.log_services().await, id),
    };
    let service = services
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?
        .into_iter()
        .find(|service| service.raw().id == id)
        .ok_or(PlatformError::Unsupported)?;
    let since = UNIX_EPOCH
        + Duration::from_secs(
            since
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs(),
        );
    let created_since = EdmDateTimeOffset::from(OffsetDateTime::from(since)).to_string();
    let entries = service
        .filter_entries(FilterQuery::ge(&"Created", created_since))
        .await
        .map_err(|error| cx.map_redfish_error(error))?
        .ok_or(PlatformError::Unsupported)?;
    Ok(entries
        .iter()
        .filter(|entry| {
            entry
                .message
                .as_ref()
                .and_then(Option::as_deref)
                .is_some_and(|message| messages.contains(&message))
        })
        .filter_map(|entry| {
            entry
                .created
                .and_then(|created| SystemTime::try_from(created).ok())
        })
        .filter(|created| *created >= since)
        .max())
}

/// The selected system's power state as the BMC reports it now; the
/// context's resolved system keeps the state it was fetched with.
pub(super) async fn current_power_state<B: Bmc>(
    cx: &OpCx<'_, B>,
) -> Result<Option<PowerState>, PlatformError> {
    Ok(cx.fresh().system().await?.power_state())
}

/// Aggregates per-supply states into one shelf state; `None` when there are no
/// supplies or they disagree or do not report.
pub(super) fn power_state_from_supplies(states: &[Option<bool>]) -> Option<PowerState> {
    if states.is_empty() {
        None
    } else if states.iter().all(|state| *state == Some(true)) {
        Some(PowerState::On)
    } else if states.iter().all(|state| *state == Some(false)) {
        Some(PowerState::Off)
    } else {
        None
    }
}

/// Power resources and reset workflows shared by power drivers.
pub(super) trait RedfishPowerExt<B: Bmc> {
    /// Succeeds once the BMC reports the host off, for operations a platform
    /// accepts only on a powered-off host. Until then it forces the host off,
    /// unless it is already powering off, and answers
    /// [`PlatformError::NotReady`], so the caller asks again later rather than
    /// this call waiting for the host.
    async fn ensure_host_off(&self) -> Result<(), PlatformError>
    where
        B::Error: ActionError;

    /// Restarts the host over IPMI when the runtime attached it, for hosts whose
    /// Redfish restart cuts power to their DPUs.
    async fn ipmi_restart(&self) -> Result<DriverOutcome, PlatformError>;

    /// The power supplies of the first chassis that has any.
    async fn power_supplies(&self) -> Result<Vec<PowerSupply<B>>, PlatformError>;
}

impl<B: Bmc> RedfishPowerExt<B> for OpCx<'_, B> {
    async fn ensure_host_off(&self) -> Result<(), PlatformError>
    where
        B::Error: ActionError,
    {
        let state = current_power_state(self).await?;
        match state {
            Some(PowerState::Off) => return Ok(()),
            Some(PowerState::PoweringOff) => {}
            _ => {
                StandardPower.set(self, ResetType::ForceOff).await?;
            }
        }
        Err(PlatformError::NotReady {
            message: format!("the host reports power state {state:?}, not Off"),
        })
    }

    async fn ipmi_restart(&self) -> Result<DriverOutcome, PlatformError> {
        self.ipmi()
            .ok_or(PlatformError::Unsupported)?
            .chassis_power_reset()
            .await
            .map(|()| DriverOutcome::complete())
    }

    async fn power_supplies(&self) -> Result<Vec<PowerSupply<B>>, PlatformError> {
        for chassis in &self.all_chassis().await? {
            let supplies = chassis
                .power_supplies()
                .await
                .map_err(|error| self.map_redfish_error(error))?;
            if !supplies.is_empty() {
                return Ok(supplies);
            }
        }
        Ok(Vec::new())
    }
}

#[cfg(test)]
mod tests {
    use bmc_mock::test_support::TestBmc;
    use carbide_test_support::value_scenarios;
    use serde_json::{Value, json};

    use super::*;
    use crate::power::hpe::ilo::IloPower;
    use crate::power::lenovo::xcc::XccPower;
    use crate::power::nvidia::bluefield::BlueFieldPower;
    use crate::power::nvidia::bluefield4::BlueField4Power;
    use crate::power::nvidia::openbmc::Gbx00Power;
    use crate::test_support::{Fixture, body, path};

    /// An off host passes at once; any other host answers `NotReady` without
    /// waiting, after a ForceOff unless it is already powering off.
    #[tokio::test]
    async fn a_host_not_yet_off_is_forced_off_and_not_ready() {
        const SYSTEM: &str = "/redfish/v1/Systems/1";
        const RESET: &str = "/redfish/v1/Systems/1/Actions/ComputerSystem.Reset";
        for (power_state, ready, forced_off) in [
            ("Off", true, false),
            ("On", false, true),
            ("PoweringOn", false, true),
            ("PoweringOff", false, false),
        ] {
            let bmc = Fixture::new("Contoso", "Server", "1", "1")
                .document(
                    SYSTEM,
                    json!({
                        "@odata.id": SYSTEM,
                        "Id": "1",
                        "Name": "System",
                        "PowerState": power_state,
                        "Actions": {"#ComputerSystem.Reset": {"target": RESET}},
                    }),
                )
                .build()
                .await;
            let cx = bmc.cx().await;

            let result = cx.ensure_host_off().await;
            assert_eq!(result.is_ok(), ready, "{power_state}: {result:?}");
            if !ready {
                assert!(
                    matches!(result, Err(PlatformError::NotReady { .. })),
                    "{power_state}: {result:?}"
                );
            }
            let writes: Vec<_> = bmc
                .writes()
                .iter()
                .map(|write| (path(write).to_string(), body(write)))
                .collect();
            let expected = if forced_off {
                vec![(RESET.to_string(), json!({"ResetType": "ForceOff"}))]
            } else {
                Vec::new()
            };
            assert_eq!(writes, expected, "{power_state}");
        }
    }

    #[test]
    fn supplies_agree_on_a_state_or_report_it_unknown() {
        value_scenarios!(run = |states: Vec<Option<bool>>| power_state_from_supplies(&states);
            "agreeing supplies" {
                vec![Some(true), Some(true)] => Some(PowerState::On),
                vec![Some(false)] => Some(PowerState::Off),
            }
            "unknown" {
                Vec::new() => None,
                vec![Some(true), Some(false)] => None,
                vec![Some(true), None] => None,
            }
        );
    }

    const SYSTEM: &str = "/redfish/v1/Systems/1";
    const MANAGER: &str = "/redfish/v1/Managers/1";

    /// `fixture` with `owner`, a system or manager, serving one log service
    /// `id` whose entries are `(message, created)`.
    fn with_log(fixture: Fixture, owner: &str, id: &str, entries: &[(&str, &str)]) -> Fixture {
        let owner_id = owner.rsplit('/').next().expect("owner has an Id");
        let services = format!("{owner}/LogServices");
        let service = format!("{services}/{id}");
        let collection = format!("{service}/Entries");
        let members: Vec<Value> = entries
            .iter()
            .enumerate()
            .map(|(index, (message, created))| {
                json!({"@odata.id": format!("{collection}/{index}"),
                       "@odata.type": "#LogEntry.v1_15_0.LogEntry",
                       "Id": index.to_string(), "Name": "Log Entry", "EntryType": "Event",
                       "Severity": "OK", "Message": message, "Created": created})
            })
            .collect();
        fixture
            .document(
                owner,
                json!({"@odata.id": owner, "Id": owner_id, "Name": owner_id,
                       "LogServices": {"@odata.id": services}}),
            )
            .document(
                &services,
                json!({"@odata.id": services,
                       "@odata.type": "#LogServiceCollection.LogServiceCollection",
                       "Name": "Log Services", "Members": [{"@odata.id": service}]}),
            )
            .document(
                &service,
                json!({"@odata.id": service, "@odata.type": "#LogService.v1_5_0.LogService",
                       "Id": id, "Name": id, "Entries": {"@odata.id": collection}}),
            )
            .document(
                &collection,
                json!({"@odata.id": collection,
                       "@odata.type": "#LogEntryCollection.LogEntryCollection",
                       "Name": "Log Entries", "Members": members}),
            )
    }

    fn at(timestamp: &str) -> SystemTime {
        SystemTime::try_from(timestamp.parse::<EdmDateTimeOffset>().expect("RFC 3339"))
            .expect("representable")
    }

    /// `None` for `Unsupported`, the restart time otherwise.
    fn observed(
        result: Result<Option<SystemTime>, PlatformError>,
        scenario: &str,
    ) -> Option<Option<SystemTime>> {
        match result {
            Ok(restarted) => Some(restarted),
            Err(PlatformError::Unsupported) => None,
            Err(error) => panic!("{scenario}: {error:?}"),
        }
    }

    /// The newest restart message created at or after `since`'s whole second
    /// counts, whatever else the BMC returns for the `Created ge` filter at
    /// that second; a BMC without the log cannot say.
    #[tokio::test]
    async fn the_newest_restart_message_since_the_whole_second_counts() {
        struct Case {
            scenario: &'static str,
            /// The `Id` of the log service the BMC serves.
            id: &'static str,
            entries: &'static [(&'static str, &'static str)],
            /// `None` for `Unsupported`.
            expected: Option<Option<SystemTime>>,
        }
        const MESSAGES: &[&str] = &["Reset", "Restored"];
        let since = at("2026-11-19T01:00:00.700Z");
        let cases = [
            Case {
                scenario: "the newest of several restarts",
                id: "EventLog",
                entries: &[
                    ("Reset", "2026-11-19T01:00:30Z"),
                    ("Restored", "2026-11-19T01:02:00Z"),
                    ("Fan replaced", "2026-11-19T01:05:00Z"),
                ],
                expected: Some(Some(at("2026-11-19T01:02:00Z"))),
            },
            Case {
                scenario: "earlier in since's second",
                id: "EventLog",
                entries: &[("Reset", "2026-11-19T01:00:00.200Z")],
                expected: Some(Some(at("2026-11-19T01:00:00.200Z"))),
            },
            Case {
                scenario: "before since, though the BMC returned it",
                id: "EventLog",
                entries: &[("Reset", "2026-11-19T00:59:59Z")],
                expected: Some(None),
            },
            Case {
                scenario: "no restart message",
                id: "EventLog",
                entries: &[("Fan replaced", "2026-11-19T01:05:00Z")],
                expected: Some(None),
            },
            Case {
                scenario: "no such log service",
                id: "AuditLog",
                entries: &[("Reset", "2026-11-19T01:02:00Z")],
                expected: None,
            },
        ];
        for Case {
            scenario,
            id,
            entries,
            expected,
        } in cases
        {
            let bmc = with_log(
                Fixture::new("Contoso", "Server", "1", "1"),
                SYSTEM,
                id,
                entries,
            )
            .build()
            .await;
            let cx = bmc.cx().await;

            let result =
                restart_logged_since(&cx, RestartLog::System("EventLog"), MESSAGES, since).await;

            assert_eq!(observed(result, scenario), expected, "{scenario}");
            if expected.is_some() {
                let filters: Vec<String> = bmc
                    .requests()
                    .iter()
                    .filter(|request| {
                        path(request).starts_with(&format!("{SYSTEM}/LogServices/EventLog/Entries"))
                    })
                    .filter_map(|request| {
                        url::Url::parse(&request.uri)
                            .ok()?
                            .query_pairs()
                            .find_map(|(key, value)| (key == "$filter").then(|| value.into_owned()))
                    })
                    .collect();
                assert_eq!(filters, ["Created ge '2026-11-19T01:00:00Z'"], "{scenario}");
            }
        }
    }

    /// Each platform reads restarts from the log service and messages its
    /// BMC writes them to; standard Redfish names none.
    #[tokio::test]
    async fn each_platform_reads_restarts_from_its_own_log() {
        struct Case {
            scenario: &'static str,
            driver: &'static dyn Power<TestBmc>,
            /// The system or manager serving the log.
            owner: &'static str,
            /// The `Id` of the log service the BMC serves.
            id: &'static str,
            message: &'static str,
            supported: bool,
        }
        let restarted = "2026-11-19T01:02:00Z";
        let cases = [
            Case {
                scenario: "HPE iLO",
                driver: &IloPower,
                owner: MANAGER,
                id: "IEL",
                message: "Server power restored.",
                supported: true,
            },
            Case {
                scenario: "Lenovo XCC",
                driver: &XccPower,
                owner: SYSTEM,
                id: "AuditLog",
                message: "The server is restarted by chassis control command.",
                supported: true,
            },
            Case {
                scenario: "BlueField",
                driver: &BlueFieldPower,
                owner: SYSTEM,
                id: "EventLog",
                message: "BMC IP Address Deleted",
                supported: true,
            },
            Case {
                scenario: "BlueField-4",
                driver: &BlueField4Power,
                owner: SYSTEM,
                id: "EventLog",
                message: "DPU Warm Reset",
                supported: true,
            },
            Case {
                scenario: "GB200 and GB300",
                driver: &Gbx00Power,
                owner: SYSTEM,
                id: "EventLog",
                message: "The property ResetType was assigned the value 'ForceWarmReboot' due to modification by the service.",
                supported: true,
            },
            Case {
                scenario: "standard Redfish",
                driver: &StandardPower,
                owner: SYSTEM,
                id: "EventLog",
                message: "DPU Warm Reset",
                supported: false,
            },
        ];
        for Case {
            scenario,
            driver,
            owner,
            id,
            message,
            supported,
        } in cases
        {
            let bmc = with_log(
                Fixture::new("Contoso", "Server", "1", "1"),
                owner,
                id,
                &[(message, restarted)],
            )
            .build()
            .await;
            let cx = bmc.cx().await;

            let result = driver
                .restarted_since(&cx, at("2026-11-19T01:00:00Z"))
                .await;

            let expected = supported.then(|| Some(at(restarted)));
            assert_eq!(observed(result, scenario), expected, "{scenario}");
        }
    }
}
