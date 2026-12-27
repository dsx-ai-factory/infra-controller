/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::collections::BTreeMap;

use async_trait::async_trait;
use bmc_platform::{
    BiosAttributePattern, DriverOutcome, FixedBiosSettings, Lockdown, LockdownDesiredState,
    LockdownScope, LockdownStatus, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;
use serde_json::Value;

use crate::lockdown::support::{
    RedfishLockdownExt as _, reported, signal, state_from_signals, status,
};
use crate::resources::RedfishResourcesExt as _;

/// A BIOS attribute whose two values mean locked and unlocked.
struct LockedAttribute {
    key: &'static str,
    locked: &'static str,
    unlocked: &'static str,
}

/// Lenovo GB300 AMI: like MegaRAC, except this BIOS prefixes enum values
/// with the attribute name and exposes no KCS access control. A full change
/// finds the host interface before staging the BIOS, so a BMC without one is
/// left as it was.
pub(crate) struct Gb300Lockdown;

const HOST: &[LockedAttribute] = &[LockedAttribute {
    key: "USB000",
    locked: "USB000Disabled",
    unlocked: "USB000Enabled",
}];

#[async_trait]
impl<B: Bmc> Lockdown<B> for Gb300Lockdown {
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        FixedBiosSettings::new(
            HOST.iter()
                .map(|attribute| BiosAttributePattern::Exact(attribute.key)),
        )
    }

    async fn status(&self, cx: &OpCx<'_, B>) -> Result<LockdownStatus, PlatformError> {
        let bios = cx.bios().await?;
        let values: Vec<(&str, Option<String>)> = HOST
            .iter()
            .map(|attribute| {
                let value = bios
                    .attribute(attribute.key)
                    .and_then(|value| value.str_value().map(str::to_owned));
                (attribute.key, value)
            })
            .collect();
        let signals: Vec<_> = HOST
            .iter()
            .zip(&values)
            .map(|(attribute, (_, value))| {
                signal(value.as_deref(), attribute.locked, attribute.unlocked)
            })
            .collect();
        let (bmc, interface) = cx.host_interface_state().await?;
        let mut message: Vec<String> = values
            .iter()
            .map(|(key, value)| format!("{key}={}", reported(value)))
            .collect();
        message.push(format!("host_interface={}", reported(&interface)));
        Ok(status(
            state_from_signals(&signals),
            bmc,
            message.join(", "),
        ))
    }

    async fn set(
        &self,
        cx: &OpCx<'_, B>,
        scope: LockdownScope,
        desired: LockdownDesiredState,
    ) -> Result<DriverOutcome, PlatformError> {
        if scope == LockdownScope::BmcSystemLockdown {
            return Err(PlatformError::Unsupported);
        }
        let enabled = desired == LockdownDesiredState::Enabled;
        if scope == LockdownScope::All {
            cx.require_host_interface().await?;
        }
        let mut outcome = DriverOutcome::complete();
        if matches!(scope, LockdownScope::Host | LockdownScope::All) {
            let attributes: BTreeMap<String, Value> = HOST
                .iter()
                .map(|attribute| {
                    let value = if enabled {
                        attribute.locked
                    } else {
                        attribute.unlocked
                    };
                    (attribute.key.to_string(), Value::from(value))
                })
                .collect();
            outcome = outcome.merge(cx.stage_bios_attributes(&attributes).await?);
        }
        if matches!(scope, LockdownScope::Bmc | LockdownScope::All) {
            outcome = outcome.merge(cx.set_first_host_interface(!enabled).await?);
        }
        Ok(outcome)
    }
}
