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
use std::collections::{BTreeMap, HashMap};

use config_version::ConfigVersion;
use model::uefi_settings::{
    DeleteUefiSettingsBaseline, NewUefiSettingsBaseline, UefiSettingsBaseline,
    UefiSettingsDocument, UpdateUefiSettingsBaseline, validate_baseline_hardware_class,
};
use prost_types::value::Kind;
use serde_json::{Number, Value};

use crate as rpc;
use crate::errors::RpcDataConversionError;

const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_992.0;

/// The JSON form of the UEFI setting `name`, which must be a string, a
/// boolean or an integer.
pub fn json_value(name: &str, value: prost_types::Value) -> Result<Value, RpcDataConversionError> {
    let invalid = |kind: &str| {
        RpcDataConversionError::InvalidValue(
            kind.to_string(),
            format!("UEFI setting {name} must be a string, a boolean or an integer"),
        )
    };
    match value.kind.ok_or_else(|| invalid("an unset value"))? {
        Kind::StringValue(text) => Ok(Value::String(text)),
        Kind::BoolValue(flag) => Ok(Value::Bool(flag)),
        Kind::NumberValue(number) if number.fract() == 0.0 && number.abs() < MAX_EXACT_INTEGER => {
            Ok(Value::Number(Number::from(number as i64)))
        }
        Kind::NumberValue(number) => Err(invalid(&number.to_string())),
        Kind::NullValue(_) => Err(invalid("null")),
        Kind::StructValue(_) => Err(invalid("a struct")),
        Kind::ListValue(_) => Err(invalid("a list")),
    }
}

/// The protobuf form of a stored UEFI setting value.
pub fn proto_value(value: &Value) -> prost_types::Value {
    let kind = match value {
        Value::String(text) => Kind::StringValue(text.clone()),
        Value::Bool(flag) => Kind::BoolValue(*flag),
        Value::Number(number) => Kind::NumberValue(number.as_f64().unwrap_or_default()),
        other => Kind::StringValue(other.to_string()),
    };
    prost_types::Value { kind: Some(kind) }
}

fn parse_settings(
    settings: HashMap<String, prost_types::Value>,
) -> Result<UefiSettingsDocument, RpcDataConversionError> {
    let attributes = settings
        .into_iter()
        .map(|(name, value)| {
            let value = json_value(&name, value)?;
            Ok((name, value))
        })
        .collect::<Result<BTreeMap<_, _>, RpcDataConversionError>>()?;
    let document = UefiSettingsDocument { attributes };
    document
        .validate()
        .map_err(|error| RpcDataConversionError::InvalidArgument(error.to_string()))?;
    Ok(document)
}

fn parse_hardware_class(value: String) -> Result<String, RpcDataConversionError> {
    validate_baseline_hardware_class(&value)
        .map_err(|error| RpcDataConversionError::InvalidArgument(error.to_string()))?;
    Ok(value)
}

fn parse_if_version_match(
    value: Option<String>,
) -> Result<Option<ConfigVersion>, RpcDataConversionError> {
    value
        .map(|version| {
            version
                .parse()
                .map_err(|_| RpcDataConversionError::InvalidConfigVersion(version))
        })
        .transpose()
}

impl From<UefiSettingsBaseline> for rpc::forge::UefiSettingsBaseline {
    fn from(value: UefiSettingsBaseline) -> Self {
        Self {
            hardware_class: value.hardware_class,
            version: value.version.to_string(),
            settings: value
                .settings
                .attributes
                .iter()
                .map(|(name, value)| (name.clone(), proto_value(value)))
                .collect(),
            updated_at: Some(value.updated_at.into()),
            updated_by: value.updated_by,
        }
    }
}

impl TryFrom<rpc::forge::CreateUefiSettingsBaselineRequest> for NewUefiSettingsBaseline {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::forge::CreateUefiSettingsBaselineRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            hardware_class: parse_hardware_class(value.hardware_class)?,
            settings: parse_settings(value.settings)?,
        })
    }
}

impl TryFrom<rpc::forge::UpdateUefiSettingsBaselineRequest> for UpdateUefiSettingsBaseline {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::forge::UpdateUefiSettingsBaselineRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            hardware_class: parse_hardware_class(value.hardware_class)?,
            settings: parse_settings(value.settings)?,
            if_version_match: parse_if_version_match(value.if_version_match)?,
        })
    }
}

impl TryFrom<rpc::forge::DeleteUefiSettingsBaselineRequest> for DeleteUefiSettingsBaseline {
    type Error = RpcDataConversionError;

    fn try_from(value: rpc::forge::DeleteUefiSettingsBaselineRequest) -> Result<Self, Self::Error> {
        Ok(Self {
            hardware_class: value.hardware_class,
            if_version_match: parse_if_version_match(value.if_version_match)?,
        })
    }
}

#[cfg(test)]
mod tests {
    use prost_types::{ListValue, Struct};
    use serde_json::json;

    use super::*;

    fn value(kind: Kind) -> prost_types::Value {
        prost_types::Value { kind: Some(kind) }
    }

    #[test]
    fn settings_round_trip_as_strings_booleans_and_integers() {
        for setting in [json!("NPS4"), json!(true), json!(48), json!(-2)] {
            assert_eq!(
                json_value("Setting", proto_value(&setting)).unwrap(),
                setting
            );
        }
    }

    #[test]
    fn other_values_are_refused() {
        for refused in [
            prost_types::Value { kind: None },
            value(Kind::NullValue(0)),
            value(Kind::NumberValue(1.5)),
            value(Kind::NumberValue(MAX_EXACT_INTEGER)),
            value(Kind::ListValue(ListValue { values: vec![] })),
            value(Kind::StructValue(Struct::default())),
        ] {
            assert!(
                json_value("Setting", refused.clone()).is_err(),
                "{refused:?}"
            );
        }
    }

    #[test]
    fn requests_become_validated_baselines() {
        let request = rpc::forge::UpdateUefiSettingsBaselineRequest {
            hardware_class: "lenovo_thinksystem-sr675-v3".to_string(),
            settings: HashMap::from([
                (
                    "Memory_NUMANodesPerSocket".to_string(),
                    value(Kind::StringValue("NPS4".to_string())),
                ),
                ("Processors_SMT".to_string(), value(Kind::BoolValue(false))),
            ]),
            if_version_match: Some(ConfigVersion::initial().to_string()),
        };
        let update = UpdateUefiSettingsBaseline::try_from(request).unwrap();
        assert_eq!(
            update.settings.attributes,
            BTreeMap::from([
                ("Memory_NUMANodesPerSocket".to_string(), json!("NPS4")),
                ("Processors_SMT".to_string(), json!(false)),
            ])
        );
        assert_eq!(
            update.if_version_match.map(|version| version.version_nr()),
            Some(ConfigVersion::initial().version_nr())
        );
    }

    #[test]
    fn requests_with_a_bad_class_settings_or_version_are_refused() {
        let numa = HashMap::from([(
            "Memory_NUMANodesPerSocket".to_string(),
            value(Kind::StringValue("NPS4".to_string())),
        )]);
        for (hardware_class, settings) in [
            ("any", numa.clone()),
            ("unknown_nomodel", numa.clone()),
            ("Not A Class", numa),
            ("lenovo_thinksystem-sr675-v3", HashMap::new()),
            (
                "lenovo_thinksystem-sr675-v3",
                HashMap::from([("Half".to_string(), value(Kind::NumberValue(0.5)))]),
            ),
        ] {
            let request = rpc::forge::CreateUefiSettingsBaselineRequest {
                hardware_class: hardware_class.to_string(),
                settings,
            };
            assert!(
                NewUefiSettingsBaseline::try_from(request).is_err(),
                "{hardware_class}"
            );
        }
        let delete = rpc::forge::DeleteUefiSettingsBaselineRequest {
            hardware_class: "lenovo_thinksystem-sr675-v3".to_string(),
            if_version_match: Some("not-a-version".to_string()),
        };
        assert!(DeleteUefiSettingsBaseline::try_from(delete).is_err());
    }
}
