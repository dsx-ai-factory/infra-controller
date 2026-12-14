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
use bmc_backend::BackendBmc;
use bmc_platform::{BiosDiff, BiosSettings};
use config_version::ConfigVersion;
use futures_util::FutureExt;
use health_report::{HealthProbeAlert, HealthReport};
use model::machine::ManagedHostStateSnapshot;
use serde_json::Value;
use state_controller::db_write_batch::WriteOpFn;
use state_controller::state_handler::{StateHandlerContext, StateHandlerError};

use crate::context::{MachineStateHandlerContextObjects, MachineStateHandlerServices};
use crate::platform_config::Baseline;

const MAX_LISTED_SETTINGS: usize = 20;

#[derive(Clone, Debug)]
pub(super) struct HostBaseline {
    pub(super) hardware_class: String,
    pub(super) version: ConfigVersion,
    pub(super) baseline: Baseline,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct BaselineDrift {
    pub(super) hardware_class: String,
    pub(super) version: ConfigVersion,
    pub(super) mismatched: Vec<BiosDiff>,
    pub(super) unreported: Vec<String>,
    pub(super) unwritten: Option<String>,
}

impl BaselineDrift {
    pub(super) fn needs_write(&self) -> bool {
        !self.mismatched.is_empty()
    }

    fn message(&self) -> String {
        let mut parts: Vec<String> = self
            .unwritten
            .iter()
            .map(|reason| format!("not written: {reason}"))
            .collect();
        parts.extend(
            self.mismatched
                .iter()
                .take(MAX_LISTED_SETTINGS)
                .map(|difference| {
                    format!(
                        "{} expected {}, BMC reports {}",
                        difference.key,
                        difference.expected,
                        difference
                            .actual
                            .as_ref()
                            .map_or_else(|| "nothing".to_string(), Value::to_string)
                    )
                }),
        );
        if self.mismatched.len() > MAX_LISTED_SETTINGS {
            parts.push(format!(
                "{} more",
                self.mismatched.len() - MAX_LISTED_SETTINGS
            ));
        }
        if !self.unreported.is_empty() {
            parts.push(format!(
                "BMC does not report {}",
                self.unreported.join(", ")
            ));
        }
        format!(
            "UEFI settings baseline {} for {}: {}",
            self.version,
            self.hardware_class,
            parts.join("; ")
        )
    }
}

pub(super) fn machine_is_free(mh_snapshot: &ManagedHostStateSnapshot) -> bool {
    mh_snapshot
        .instance
        .as_ref()
        .is_none_or(|instance| instance.deleted.is_some())
}

pub(super) async fn load_baseline(
    services: &MachineStateHandlerServices,
    bmc: &BackendBmc,
    mh_snapshot: &ManagedHostStateSnapshot,
) -> Result<Option<HostBaseline>, StateHandlerError> {
    if matches!(bmc, BackendBmc::Libredfish(_)) {
        return Ok(None);
    }
    let Some(address) = mh_snapshot.host_snapshot.status.bmc_info.ip else {
        return Ok(None);
    };
    let Some(stored) =
        db::uefi_settings_baseline::find_for_bmc_ip(&services.db_pool, address).await?
    else {
        return Ok(None);
    };
    Ok(Some(HostBaseline {
        hardware_class: stored.hardware_class,
        version: stored.version,
        baseline: Baseline {
            settings: BiosSettings {
                attributes: stored.settings.attributes,
            },
            write: machine_is_free(mh_snapshot),
        },
    }))
}

pub(super) fn baseline_drift(
    baseline: Option<&HostBaseline>,
    differences: &[BiosDiff],
    unresolved_drivers: Option<&str>,
) -> Option<BaselineDrift> {
    let baseline = baseline.filter(|baseline| baseline.baseline.write)?;
    let mut mismatched = Vec::new();
    let mut unreported = Vec::new();
    for difference in differences {
        match &difference.actual {
            None => unreported.push(difference.key.clone()),
            Some(actual) if !bios_value_matches(actual, &difference.expected) => {
                mismatched.push(difference.clone())
            }
            Some(_) => {}
        }
    }
    let unwritten = unresolved_drivers.map(str::to_string);
    (!mismatched.is_empty() || !unreported.is_empty() || unwritten.is_some()).then(|| {
        BaselineDrift {
            hardware_class: baseline.hardware_class.clone(),
            version: baseline.version,
            mismatched,
            unreported,
            unwritten,
        }
    })
}

pub(super) fn bios_value_matches(have: &Value, want: &Value) -> bool {
    match (have, want) {
        (Value::Number(have), Value::Number(want)) => have.as_f64() == want.as_f64(),
        (Value::String(text), Value::Number(number))
        | (Value::Number(number), Value::String(text)) => {
            text.trim().parse::<f64>().ok() == number.as_f64()
        }
        (Value::String(text), Value::Bool(flag)) | (Value::Bool(flag), Value::String(text)) => text
            .trim()
            .eq_ignore_ascii_case(if *flag { "true" } else { "false" }),
        _ => have == want,
    }
}

pub(super) fn drift_report(drift: Option<&BaselineDrift>) -> HealthReport {
    let mut report = HealthReport::empty(HealthReport::UEFI_SETTINGS_SOURCE.to_string());
    report.observed_at = Some(chrono::Utc::now());
    report.alerts = drift
        .map(|drift| {
            HealthProbeAlert::uefi_settings_not_applied(
                drift.hardware_class.clone(),
                drift.message(),
            )
        })
        .into_iter()
        .collect();
    report
}

pub(super) fn record_drift(
    ctx: &mut StateHandlerContext<'_, MachineStateHandlerContextObjects>,
    mh_snapshot: &ManagedHostStateSnapshot,
    drift: Option<&BaselineDrift>,
) {
    let stored = mh_snapshot
        .host_snapshot
        .health_reports
        .merges
        .contains_key(HealthReport::UEFI_SETTINGS_SOURCE);
    if drift.is_none() && !stored {
        return;
    }
    if let Some(drift) = drift {
        tracing::warn!(
            machine_id = %mh_snapshot.host_snapshot.id,
            hardware_class = %drift.hardware_class,
            baseline_version = %drift.version,
            mismatched = drift.mismatched.len(),
            unreported = ?drift.unreported,
            unwritten = ?drift.unwritten,
            "UEFI settings differ from the baseline"
        );
    }
    let machine_id = mh_snapshot.host_snapshot.id.into();
    let report = drift_report(drift);
    let write: WriteOpFn = Box::new(move |txn| {
        async move {
            db::machine::update_uefi_settings_health_report(txn, &machine_id, &report).await?;
            Ok(())
        }
        .boxed()
    });
    ctx.pending_db_writes.push(write);
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use serde_json::json;

    use super::*;

    fn host_baseline(write: bool) -> HostBaseline {
        HostBaseline {
            hardware_class: "lenovo_thinksystem-sr675-v3".to_string(),
            version: ConfigVersion::initial(),
            baseline: Baseline {
                settings: BiosSettings::default(),
                write,
            },
        }
    }

    fn difference(key: &str, expected: Value, actual: Option<Value>) -> BiosDiff {
        BiosDiff {
            key: key.to_string(),
            expected,
            actual,
        }
    }

    #[test]
    fn bios_values_match_across_the_types_a_bmc_reports() {
        value_scenarios!(run = |(have, want): (Value, Value)| bios_value_matches(&have, &want);
            "equal values" {
                (json!("Enabled"), json!("Enabled")) => true,
                (json!(3), json!(3)) => true,
            }
            "numbers and booleans a BMC reports as strings" {
                (json!(" 3 "), json!(3)) => true,
                (json!(3), json!("3")) => true,
                (json!("TRUE"), json!(true)) => true,
                (json!(false), json!("false")) => true,
            }
            "different values" {
                (json!("Enabled"), json!("Disabled")) => false,
                (json!("enabled"), json!("Enabled")) => false,
                (json!("x"), json!(3)) => false,
                (json!("yes"), json!(true)) => false,
            }
        );
    }

    #[test]
    fn drift_splits_mismatched_and_unreported_settings_and_ignores_equal_encodings() {
        let differences = [
            difference(
                "Memory_NUMANodesPerSocket",
                json!("NPS4"),
                Some(json!("NPS1")),
            ),
            difference("Power_CStateLimit", json!(2), Some(json!("2"))),
            difference("Typo_Setting", json!(true), None),
        ];
        let drift = baseline_drift(Some(&host_baseline(true)), &differences, None).expect("drift");
        assert_eq!(drift.mismatched, differences[..1]);
        assert_eq!(drift.unreported, ["Typo_Setting"]);
        assert!(drift.needs_write());
        let message = drift.message();
        assert!(
            message.contains(r#"Memory_NUMANodesPerSocket expected "NPS4", BMC reports "NPS1""#),
            "{message}"
        );
        assert!(
            message.contains("BMC does not report Typo_Setting"),
            "{message}"
        );

        let unreported_only =
            baseline_drift(Some(&host_baseline(true)), &differences[2..], None).expect("drift");
        assert!(!unreported_only.needs_write());
        assert!(baseline_drift(Some(&host_baseline(true)), &differences[1..2], None).is_none());
    }

    #[test]
    fn hosts_that_are_not_free_and_hosts_without_a_baseline_have_no_drift() {
        let differences = [difference("Smt", json!(true), Some(json!(false)))];
        assert!(baseline_drift(Some(&host_baseline(false)), &differences, None).is_none());
        assert!(baseline_drift(None, &differences, None).is_none());
    }

    #[test]
    fn a_baseline_left_unwritten_for_an_unresolved_driver_is_reported() {
        let reason = "NICo cannot resolve a driver for console on BMC 192.0.2.10";
        let drift = baseline_drift(Some(&host_baseline(true)), &[], Some(reason)).expect("drift");
        assert!(!drift.needs_write());
        let report = drift_report(Some(&drift));
        assert_eq!(report.alerts.len(), 1);
        let alert = &report.alerts[0];
        assert_eq!(alert.id.to_string(), "UefiSettingsNotApplied");
        assert!(alert.classifications.is_empty());
        assert_eq!(
            alert.message,
            format!(
                "UEFI settings baseline {} for lenovo_thinksystem-sr675-v3: not written: {reason}",
                drift.version
            )
        );
        assert!(baseline_drift(Some(&host_baseline(false)), &[], Some(reason)).is_none());
    }

    #[test]
    fn the_alert_names_the_class_and_does_not_block_allocation() {
        let drift = baseline_drift(
            Some(&host_baseline(true)),
            &[difference("Smt", json!(true), Some(json!(false)))],
            None,
        );
        let report = drift_report(drift.as_ref());
        assert_eq!(report.source, HealthReport::UEFI_SETTINGS_SOURCE);
        assert_eq!(report.alerts.len(), 1);
        let alert = &report.alerts[0];
        assert_eq!(alert.id.to_string(), "UefiSettingsNotApplied");
        assert_eq!(alert.target.as_deref(), Some("lenovo_thinksystem-sr675-v3"));
        assert!(alert.classifications.is_empty());
        assert!(drift_report(None).alerts.is_empty());
    }

    #[test]
    fn long_drift_lists_are_cut_short() {
        let differences: Vec<BiosDiff> = (0..MAX_LISTED_SETTINGS + 3)
            .map(|index| difference(&format!("S{index:02}"), json!(1), Some(json!(0))))
            .collect();
        let message = baseline_drift(Some(&host_baseline(true)), &differences, None)
            .expect("drift")
            .message();
        assert!(message.contains("S19 expected"), "{message}");
        assert!(!message.contains("S20 expected"), "{message}");
        assert!(message.ends_with("3 more"), "{message}");
    }
}
