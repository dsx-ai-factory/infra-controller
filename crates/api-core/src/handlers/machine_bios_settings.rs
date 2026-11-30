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
use std::time::Duration;

use ::rpc::forge as rpc;
use bmc_vendor::BMCVendor;
use carbide_machine_controller::handler::bios_settings_report;
use carbide_utils::redfish::BmcAccessInfo;
use carbide_uuid::machine::HostMachineId;
use model::machine::HostMachine;
use model::machine::bios_settings::{
    BiosAttributes, BiosReadout, BiosSettingState, BiosSettingStatus, bios_setting_statuses,
    nico_owned_bios_setting, nico_owned_bios_settings,
};
use model::machine::machine_search_config::MachineSearchConfig;
use prost_types::value::Kind;
use serde_json::{Number, Value};
use tonic::{Request, Response, Status};

use crate::CarbideError;
use crate::api::{Api, log_request_data};
use crate::handlers::utils::convert_and_log_machine_id;

const BMC_READ_TIMEOUT: Duration = Duration::from_secs(20);

pub(crate) async fn set_machine_bios_settings(
    api: &Api,
    request: Request<rpc::SetMachineBiosSettingsRequest>,
) -> Result<Response<rpc::MachineBiosSettings>, Status> {
    log_request_data(&request);
    let request = request.into_inner();
    let machine_id: HostMachineId = convert_and_log_machine_id(request.machine_id.as_ref())?;
    let attributes = bios_attributes(request.settings)?;
    refuse_nico_owned(find_host(api, &machine_id).await?.bmc_vendor(), &attributes)?;

    let mut txn = api.txn_begin().await?;
    let settings =
        db::machine_bios_settings::set_desired(txn.as_mut(), &machine_id.into(), attributes)
            .await?;
    txn.commit().await?;

    if settings.pending_version().is_some()
        && let Err(error) = api
            .machine_state_handler_enqueuer
            .enqueue_object(&machine_id)
            .await
    {
        tracing::warn!(
            %machine_id,
            %error,
            "Could not wake the machine state handler for new BIOS settings; its next scan applies them"
        );
    }

    let machine = find_host(api, &machine_id).await?;
    let statuses = version_statuses(api, &machine, None);
    Ok(Response::new(machine_bios_settings(&machine, &statuses)))
}

pub(crate) async fn get_machine_bios_settings(
    api: &Api,
    request: Request<rpc::GetMachineBiosSettingsRequest>,
) -> Result<Response<rpc::MachineBiosSettings>, Status> {
    log_request_data(&request);
    let machine_id: HostMachineId =
        convert_and_log_machine_id(request.into_inner().machine_id.as_ref())?;
    let machine = find_host(api, &machine_id).await?;
    let statuses = within(BMC_READ_TIMEOUT, read_bios_settings(api, &machine))
        .await
        .unwrap_or_else(|error| {
            tracing::warn!(
                %machine_id,
                %error,
                "Reporting BIOS settings from their versions because the BMC could not be read"
            );
            version_statuses(api, &machine, Some(error))
        });
    Ok(Response::new(machine_bios_settings(&machine, &statuses)))
}

async fn find_host(api: &Api, machine_id: &HostMachineId) -> Result<HostMachine, CarbideError> {
    db::machine::find_one(
        &api.database_connection,
        machine_id,
        MachineSearchConfig::default(),
    )
    .await?
    .ok_or_else(|| CarbideError::NotFoundError {
        kind: "machine",
        id: machine_id.to_string(),
    })
}

fn bios_attributes(
    settings: HashMap<String, prost_types::Value>,
) -> Result<BiosAttributes, CarbideError> {
    settings
        .into_iter()
        .map(|(name, value)| {
            if name.trim().is_empty() {
                return Err(CarbideError::InvalidArgument(
                    "a BIOS setting needs a name".to_string(),
                ));
            }
            let value = bios_value(value.kind).ok_or_else(|| {
                CarbideError::InvalidArgument(format!(
                    "BIOS setting {name} must be a string, a number or a boolean"
                ))
            })?;
            Ok((name, value))
        })
        .collect()
}

fn refuse_nico_owned(vendor: BMCVendor, attributes: &BiosAttributes) -> Result<(), CarbideError> {
    match attributes
        .keys()
        .find(|name| nico_owned_bios_setting(vendor, name))
    {
        Some(name) => Err(CarbideError::InvalidArgument(format!(
            "{name} is set by NICo machine setup and cannot be changed"
        ))),
        None => Ok(()),
    }
}

fn bios_value(kind: Option<Kind>) -> Option<Value> {
    match kind? {
        Kind::StringValue(text) => Some(Value::String(text)),
        Kind::BoolValue(flag) => Some(Value::Bool(flag)),
        Kind::NumberValue(number)
            if number.fract() == 0.0 && number.abs() < 9_007_199_254_740_992.0 =>
        {
            Some(Value::Number(Number::from(number as i64)))
        }
        Kind::NumberValue(number) => Number::from_f64(number).map(Value::Number),
        Kind::NullValue(_) | Kind::StructValue(_) | Kind::ListValue(_) => None,
    }
}

fn proto_value(value: &Value) -> prost_types::Value {
    let kind = match value {
        Value::String(text) => Kind::StringValue(text.clone()),
        Value::Bool(flag) => Kind::BoolValue(*flag),
        Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
        other => Kind::StringValue(other.to_string()),
    };
    prost_types::Value { kind: Some(kind) }
}

fn bmc_access(machine: &HostMachine) -> Result<BmcAccessInfo, String> {
    let bmc = &machine.status.bmc_info;
    match (bmc.ip, bmc.mac) {
        (Some(ip), Some(mac_address)) => Ok(BmcAccessInfo {
            host: ip.to_string(),
            port: bmc.port,
            mac_address,
        }),
        _ => Err("the machine has no BMC address".to_string()),
    }
}

fn known_readout(libredfish: bool, vendor: BMCVendor, unread: Option<String>) -> BiosReadout {
    if libredfish
        && !matches!(
            vendor,
            BMCVendor::Dell | BMCVendor::Lenovo | BMCVendor::Unknown
        )
    {
        return BiosReadout::Unsupported(format!(
            "libredfish does not apply BIOS settings to the host's {vendor} BMC"
        ));
    }
    unread.map_or(BiosReadout::NotRead, BiosReadout::Unread)
}

fn version_statuses(
    api: &Api,
    machine: &HostMachine,
    unread: Option<String>,
) -> Vec<BiosSettingStatus> {
    let settings = &machine.host_profile.bios_settings;
    let vendor = machine.bmc_vendor();
    bios_setting_statuses(
        settings.desired_attributes(),
        settings,
        &known_readout(api.driver_connector.is_none(), vendor, unread),
        nico_owned_bios_settings(vendor),
    )
}

async fn within<T>(
    timeout: Duration,
    read: impl Future<Output = Result<T, String>>,
) -> Result<T, String> {
    tokio::time::timeout(timeout, read)
        .await
        .unwrap_or_else(|_| Err(format!("the BMC did not answer within {timeout:?}")))
}

async fn read_bios_settings(
    api: &Api,
    machine: &HostMachine,
) -> Result<Vec<BiosSettingStatus>, String> {
    let access = bmc_access(machine)?;
    let bmc = api
        .connect_bmc(&access)
        .await
        .map_err(|error| error.to_string())?;
    Ok(bios_settings_report(
        &bmc,
        &api.runtime_config.machine_state_handler_site_config(),
        machine,
    )
    .await)
}

fn machine_bios_settings(
    machine: &HostMachine,
    statuses: &[BiosSettingStatus],
) -> rpc::MachineBiosSettings {
    let settings = &machine.host_profile.bios_settings;
    rpc::MachineBiosSettings {
        desired_version: settings
            .desired_version()
            .map(|version| version.to_string()),
        applied_version: settings
            .applied_version()
            .map(|version| version.to_string()),
        settings: statuses.iter().map(proto_setting).collect(),
    }
}

fn proto_setting(status: &BiosSettingStatus) -> rpc::MachineBiosSetting {
    rpc::MachineBiosSetting {
        name: status.name.clone(),
        desired: status.desired.as_ref().map(proto_value),
        current: status.current.as_ref().map(proto_value),
        state: match status.state {
            BiosSettingState::Pending => rpc::MachineBiosSettingState::Pending,
            BiosSettingState::Applied => rpc::MachineBiosSettingState::Applied,
            BiosSettingState::NotApplied => rpc::MachineBiosSettingState::NotApplied,
        } as i32,
        message: status.message.clone(),
        owned: status.owned,
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};
    use serde_json::json;

    use super::*;

    fn value(kind: Kind) -> prost_types::Value {
        prost_types::Value { kind: Some(kind) }
    }

    #[test]
    fn bios_settings_cross_the_api_as_json_scalars() {
        scenarios!(run = |(name, kind): (&str, Option<Kind>)| {
            bios_attributes(HashMap::from([(
                name.to_string(),
                prost_types::Value { kind },
            )]))
            .map_err(drop)
            .map(|attributes| attributes.get(name).cloned())
        };
            "scalars keep their JSON type" {
                ("Mode", Some(Kind::StringValue("Max".to_string()))) => Yields(Some(json!("Max"))),
                ("Smt", Some(Kind::BoolValue(false))) => Yields(Some(json!(false))),
                ("Cores", Some(Kind::NumberValue(48.0))) => Yields(Some(json!(48))),
                ("Ratio", Some(Kind::NumberValue(1.5))) => Yields(Some(json!(1.5))),
            }
            "values Redfish cannot take" {
                ("Mode", None) => Fails,
                ("Mode", Some(Kind::NullValue(0))) => Fails,
                ("Mode", Some(Kind::ListValue(prost_types::ListValue { values: vec![] }))) => Fails,
                ("Mode", Some(Kind::NumberValue(f64::NAN))) => Fails,
                (" ", Some(Kind::StringValue("Max".to_string()))) => Fails,
            }
        );
    }

    #[test]
    fn nico_owned_settings_cannot_be_set_through_the_api() {
        let attributes = |name: &str| BiosAttributes::from([(name.to_string(), json!("Disabled"))]);
        scenarios!(run = |(vendor, name): (BMCVendor, &str)| {
            refuse_nico_owned(vendor, &attributes(name)).map_err(|error| error.to_string())
        };
            "settings NICo machine setup sets" {
                (BMCVendor::Lenovo, "Processors_SVMMode")
                    => FailsWith("argument is invalid: Processors_SVMMode is set by NICo machine setup and cannot be changed".to_string()),
                (BMCVendor::Dell, "BootSeqRetry")
                    => FailsWith("argument is invalid: BootSeqRetry is set by NICo machine setup and cannot be changed".to_string()),
            }
            "other settings" {
                (BMCVendor::Lenovo, "Processors_HyperThreading") => Yields(()),
                (BMCVendor::Unknown, "Processors_SVMMode") => Yields(()),
            }
        );
    }

    #[test]
    fn only_a_vendor_libredfish_does_not_configure_is_known_not_to_apply() {
        value_scenarios!(run = |(libredfish, vendor, unread): (bool, BMCVendor, Option<&str>)| {
            known_readout(libredfish, vendor, unread.map(str::to_string))
        };
            "settings NICo can apply" {
                (true, BMCVendor::Lenovo, None) => BiosReadout::NotRead,
                (true, BMCVendor::Dell, Some("timeout")) => BiosReadout::Unread("timeout".to_string()),
                (true, BMCVendor::Unknown, None) => BiosReadout::NotRead,
                (false, BMCVendor::Hpe, None) => BiosReadout::NotRead,
            }
            "settings libredfish does not apply" {
                (true, BMCVendor::Hpe, None)
                    => BiosReadout::Unsupported("libredfish does not apply BIOS settings to the host's hpe BMC".to_string()),
                (true, BMCVendor::LenovoAMI, Some("timeout"))
                    => BiosReadout::Unsupported("libredfish does not apply BIOS settings to the host's lenovoami BMC".to_string()),
            }
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_bmc_read_is_bounded_by_its_timeout() {
        assert_eq!(
            within(
                Duration::from_secs(20),
                std::future::pending::<Result<(), String>>()
            )
            .await,
            Err("the BMC did not answer within 20s".to_string())
        );
        assert_eq!(
            within(Duration::from_secs(20), async {
                Err::<(), _>("connection refused".to_string())
            })
            .await,
            Err("connection refused".to_string())
        );
        assert_eq!(
            within(Duration::from_secs(20), async { Ok::<_, String>(3) }).await,
            Ok(3)
        );
    }

    #[test]
    fn bios_values_round_trip_through_the_api() {
        for json_value in [json!("Max"), json!(true), json!(48), json!(1.5)] {
            let proto = proto_value(&json_value);
            assert_eq!(bios_value(proto.kind.clone()), Some(json_value.clone()));
            assert_eq!(
                bios_attributes(HashMap::from([(
                    "A".to_string(),
                    value(proto.kind.unwrap())
                )]))
                .unwrap()
                .get("A"),
                Some(&json_value)
            );
        }
    }
}
