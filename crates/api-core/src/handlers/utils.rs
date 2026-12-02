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

use std::borrow::Cow;
use std::net::{IpAddr, SocketAddr};

use carbide_utils::HostPortPair;
use carbide_uuid::machine::{HostMachineId, MachineId, MachineIdSubtypeTrait};
use tokio::net::lookup_host;

use crate::CarbideError;
use crate::api::{Api, log_machine_id};

// A small control-plane transaction gets ten seconds including pool acquisition
// and commit, so one blocked row cannot stop Scout reply routing indefinitely.
// Each database phase has its own bound, outside the longer reply wait.
const DATABASE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Bound a database attempt without interpreting cancellation as completion.
pub(super) async fn database_attempt<T>(
    machine_id: MachineId,
    operation: &'static str,
    attempt: impl std::future::Future<Output = crate::CarbideResult<T>>,
) -> crate::CarbideResult<T> {
    tokio::time::timeout(DATABASE_TIMEOUT, attempt)
        .await
        .map_err(|_| CarbideError::MlxCommandDeadlineExceeded {
            machine_id,
            operation,
        })?
}

/// Set a server-side statement bound as well as the outer attempt deadline.
/// A dropped SQLx future must not leave the server waiting indefinitely.
pub(super) async fn database_transaction(
    pool: &sqlx::PgPool,
) -> crate::CarbideResult<db::Transaction<'static>> {
    use db::TransactionVending as _;
    let mut txn = pool.txn_begin().await?;
    // A shorter site-configured deadline still applies to these writes.
    let query = "SELECT set_config('statement_timeout', \
        LEAST(NULLIF((EXTRACT(EPOCH FROM pg_catalog.current_setting('statement_timeout')::interval) \
            * 1000)::bigint, 0), $1::text::bigint)::text, true)";
    sqlx::query(query)
        .bind(DATABASE_TIMEOUT.as_millis().to_string())
        .execute(txn.as_pgconn())
        .await
        .map_err(|error| db::DatabaseError::query(query, error))?;
    Ok(txn)
}

const DEFAULT_BMC_HTTPS_PORT: u16 = 443;

/// `resolve_bmc_address` selects the first address from [`resolve_bmc_addresses`].
pub(super) async fn resolve_bmc_address(address: &str) -> Result<SocketAddr, tonic::Status> {
    resolve_bmc_addresses(address)
        .await?
        .into_iter()
        .next()
        .ok_or_else(|| invalid_bmc_address(address, "name resolution returned no addresses").into())
}

/// `resolve_bmc_addresses` returns all BMC addresses, defaulting to HTTPS port 443.
/// Successful resolution always returns at least one address.
///
/// Bare IP literals are handled before hostname resolution so an IPv6 address's
/// colons are never mistaken for a host/port separator. An explicit port on an
/// IPv6 literal must use the standard `[address]:port` socket syntax.
pub(super) async fn resolve_bmc_addresses(address: &str) -> Result<Vec<SocketAddr>, tonic::Status> {
    if let Some(address) = parse_numeric_bmc_address(address) {
        return Ok(vec![address]);
    }

    let lookup_target = bmc_lookup_target(address).map_err(tonic::Status::from)?;
    let addresses: Vec<_> = lookup_host(lookup_target.as_ref()).await?.collect();
    if addresses.is_empty() {
        return Err(invalid_bmc_address(address, "name resolution returned no addresses").into());
    }

    Ok(addresses)
}

fn parse_numeric_bmc_address(address: &str) -> Option<SocketAddr> {
    if let Ok(address) = address.parse::<SocketAddr>() {
        return Some(address);
    }
    if let Ok(address) = address.parse::<IpAddr>() {
        return Some(SocketAddr::new(address, DEFAULT_BMC_HTTPS_PORT));
    }

    let address = address.strip_prefix('[')?.strip_suffix(']')?;
    let address = address.parse::<IpAddr>().ok()?;
    address
        .is_ipv6()
        .then(|| SocketAddr::new(address, DEFAULT_BMC_HTTPS_PORT))
}

fn bmc_lookup_target(address: &str) -> Result<Cow<'_, str>, CarbideError> {
    if address.contains('[') || address.contains(']') {
        return Err(invalid_bmc_address(
            address,
            "brackets are only valid around an IPv6 literal",
        ));
    }

    match address
        .parse::<HostPortPair>()
        .map_err(|error| invalid_bmc_address(address, error))?
    {
        HostPortPair::HostOnly(_) => Ok(Cow::Owned(format!("{address}:{DEFAULT_BMC_HTTPS_PORT}"))),
        HostPortPair::HostAndPort(_, _) => Ok(Cow::Borrowed(address)),
        HostPortPair::PortOnly(_) => Err(invalid_bmc_address(address, "host is missing")),
    }
}

fn invalid_bmc_address(address: &str, reason: impl std::fmt::Display) -> CarbideError {
    CarbideError::InvalidArgument(format!(
        "could not resolve BMC address {address:?}: {reason}; expected a hostname or IP address with an optional port (IPv6 with an explicit port must use [address]:port)"
    ))
}

/// Converts a MachineID from RPC format to Model format
/// and logs the MachineID as MachineID for the current request.
pub(super) fn convert_and_log_machine_id<FromId, ToId>(
    id: Option<&FromId>,
) -> Result<ToId, CarbideError>
where
    FromId: Copy,
    MachineId: From<FromId>,
    ToId: MachineIdSubtypeTrait,
    ToId: TryFrom<MachineId>,
    CarbideError: From<<ToId as TryFrom<MachineId>>::Error>,
{
    let machine_id = match id {
        Some(id) => ToId::try_from(MachineId::from(*id))?,
        None => {
            return Err(CarbideError::MissingArgument("machine ID"));
        }
    };
    log_machine_id(machine_id.as_machine_id());

    Ok(machine_id)
}

/// The recorded change whose processing tried to wake the machine's state
/// handler.
#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
pub(super) enum WakeupTrigger {
    RebootCompleted,
    CleanupCompleted,
    ScoutFirmwareUpgradeStatus,
    DpuNetworkStatus,
    BootInterfaceIntent,
    NicFirmwareObservation,
}

/// A change was recorded but the machine's state handler could not be woken:
/// the machine sits idle until the next periodic enqueue, so the rate of these
/// is a leading "machine stuck" signal.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "state_handler_wakeup_failed",
    metric_name = "carbide_state_handler_wakeup_failures_total",
    component = "nico-api",
    log = warn,
    metric = counter,
    message = "Failed to wake up state handler for machine",
    describe = "Number of times a machine's state handler could not be woken after an \
                observed or desired state change"
)]
pub(super) struct StateHandlerWakeupFailed {
    #[label]
    pub(super) trigger: WakeupTrigger,
    #[context]
    pub(super) machine_id: MachineId,
    #[context]
    pub(super) err: String,
}

/// Enqueues a machine after its desired boot interface changes.
///
/// The database remains the durable source if the enqueue fails: the periodic
/// state-controller scan will try again, while this helper records the delay
/// without failing an otherwise successful API request.
pub(super) async fn enqueue_boot_interface_reconciliation(
    api: &Api,
    machine_id: HostMachineId,
    eligible: bool,
) {
    if !eligible {
        return;
    }

    if let Err(err) = api
        .machine_state_handler_enqueuer
        .enqueue_object(&machine_id)
        .await
    {
        api.instrumentation.emit(StateHandlerWakeupFailed {
            trigger: WakeupTrigger::BootInterfaceIntent,
            machine_id: machine_id.into(),
            err: err.to_string(),
        });
    }
}

#[cfg(test)]
mod tests {
    use std::str::FromStr as _;

    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use carbide_test_support::value_scenarios;

    use super::*;

    #[test]
    fn parses_numeric_bmc_addresses_with_the_expected_port() {
        value_scenarios!(
            run = |address: &str| parse_numeric_bmc_address(address);
            "default HTTPS port" {
                "192.0.2.10" => Some("192.0.2.10:443".parse().unwrap()),
                "2001:db8::10" => Some("[2001:db8::10]:443".parse().unwrap()),
                "[2001:db8::10]" => Some("[2001:db8::10]:443".parse().unwrap()),
            }

            "explicit port" {
                "192.0.2.10:8443" => Some("192.0.2.10:8443".parse().unwrap()),
                "[2001:db8::10]:8443" => Some("[2001:db8::10]:8443".parse().unwrap()),
            }

            "hostname resolution required" {
                "bmc.example.com" => None,
                "bmc.example.com:8443" => None,
            }
        );
    }

    #[test]
    fn hostname_lookup_targets_preserve_or_default_the_port() {
        value_scenarios!(
            run = |address: &str| bmc_lookup_target(address).ok().map(Cow::into_owned);
            "default HTTPS port" {
                "bmc.example.com" => Some("bmc.example.com:443".to_string()),
            }

            "explicit port" {
                "bmc.example.com:8443" => Some("bmc.example.com:8443".to_string()),
            }

            "invalid host and port forms" {
                ":8443" => None,
                "bmc.example.com:notaport" => None,
                "[192.0.2.10]" => None,
                "[192.0.2.10]:8443" => None,
            }
        );
    }

    #[tokio::test]
    async fn resolves_hostname_forms_with_the_expected_port() {
        for (scenario, address, expected_port) in [
            ("hostname", "localhost", 443),
            ("hostname and port", "localhost:8443", 8443),
        ] {
            let resolved = resolve_bmc_address(address)
                .await
                .expect("localhost should resolve");
            assert!(resolved.ip().is_loopback(), "{scenario}");
            assert_eq!(resolved.port(), expected_port, "{scenario}");
            let all_resolved = resolve_bmc_addresses(address).await.unwrap();
            let expected: Vec<_> = lookup_host(("localhost", expected_port))
                .await
                .unwrap()
                .collect();
            assert_eq!(all_resolved, expected, "{scenario}");
            assert_eq!(all_resolved.first(), Some(&resolved), "{scenario}");
        }
    }

    #[tokio::test]
    async fn invalid_bmc_address_error_describes_accepted_forms() {
        let error = resolve_bmc_address(":8443")
            .await
            .expect_err("an address without a host must be rejected");

        assert_eq!(error.code(), tonic::Code::InvalidArgument);
        assert_eq!(
            error.message(),
            "could not resolve BMC address \":8443\": host is missing; expected a hostname or IP address with an optional port (IPv6 with an explicit port must use [address]:port)"
        );
    }

    /// One emit writes the WARN line (machine id and error as fields) AND
    /// moves the counter, with every trigger variant rendering as its
    /// snake_case label value on both sides.
    #[test]
    fn wakeup_failure_logs_and_counts_by_trigger() {
        let machine_id =
            MachineId::from_str("fm100htes3rn1npvbtm5qd57dkilaag7ljugl1llmm7rfuq1ov50i0rpl30")
                .expect("a valid machine id");

        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            for trigger in [
                WakeupTrigger::RebootCompleted,
                WakeupTrigger::CleanupCompleted,
                WakeupTrigger::ScoutFirmwareUpgradeStatus,
                WakeupTrigger::DpuNetworkStatus,
                WakeupTrigger::BootInterfaceIntent,
                WakeupTrigger::NicFirmwareObservation,
            ] {
                metrics.instrumentation().emit(StateHandlerWakeupFailed {
                    trigger,
                    machine_id,
                    err: "enqueue failed".to_string(),
                });
            }
        });

        assert_eq!(logs.len(), 6);
        for log in &logs {
            assert_eq!(log.level, tracing::Level::WARN);
            assert_eq!(log.message, "Failed to wake up state handler for machine");
        }
        let field = |log: &carbide_instrument::testing::CapturedLog, name: &str| {
            log.fields
                .iter()
                .find(|(key, _)| key == name)
                .map(|(_, value)| value.clone())
        };
        assert_eq!(
            field(&logs[0], "trigger"),
            Some("reboot_completed".to_string())
        );
        assert_eq!(field(&logs[0], "machine_id"), Some(machine_id.to_string()));
        assert_eq!(field(&logs[0], "err"), Some("enqueue failed".to_string()));

        for label in [
            "reboot_completed",
            "cleanup_completed",
            "scout_firmware_upgrade_status",
            "dpu_network_status",
            "boot_interface_intent",
            "nic_firmware_observation",
        ] {
            assert_eq!(
                metrics.counter_delta(
                    "carbide_state_handler_wakeup_failures_total",
                    &[("trigger", label)],
                ),
                1.0,
                "counter for trigger={label}"
            );
        }
    }
}
