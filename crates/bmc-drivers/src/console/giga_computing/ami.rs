/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use async_trait::async_trait;
use bmc_platform::{
    Console, ConsoleSpec, ConsoleStatus, DriverOutcome, FixedBiosSettings, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;

use crate::console::support::{
    AttrExpectation, RedfishConsoleExt as _, attr, attr_status, fixed_settings, ipmi_sol_spec,
};
use crate::resources::RedfishResourcesExt as _;

/// Giga Computing AMI BIOS console attributes: AMI's set, with the bit-rate
/// keys spelled `TER021`/`TER020` and the out-of-band port `COM1/SOL`.
pub(crate) struct GigaComputingAmiConsole;

const ATTRS: &[AttrExpectation] = &[
    attr("TER001", &["Enabled"], &["Disabled"]),
    attr("TER010", &["Enabled"], &["Disabled"]),
    attr("TER06B", &["COM1/SOL"], &[]),
    attr("TER021", &["115200"], &[]),
    attr("TER020", &["115200"], &[]),
    attr("TER012", &["VT100Plus"], &[]),
    attr("TER011", &["VT-UTF8"], &[]),
    attr("TER05D", &["None"], &[]),
];

#[async_trait]
impl<B: Bmc> Console<B> for GigaComputingAmiConsole {
    fn reserved_bios_attributes(&self) -> FixedBiosSettings {
        fixed_settings(ATTRS)
    }

    async fn setup(&self, cx: &OpCx<'_, B>) -> Result<DriverOutcome, PlatformError> {
        cx.setup_console_bios_attributes(ATTRS).await
    }

    async fn status(&self, cx: &OpCx<'_, B>) -> Result<ConsoleStatus, PlatformError> {
        Ok(attr_status(
            &cx.current_bios_settings().await?.attributes,
            ATTRS,
        ))
    }

    fn spec(&self) -> Result<ConsoleSpec, PlatformError> {
        ipmi_sol_spec()
    }
}

#[cfg(test)]
mod tests {
    use bmc_mock::test_support::TestBmc;

    use super::*;

    #[test]
    fn spec_uses_ipmi_sol() {
        let spec = Console::<TestBmc>::spec(&GigaComputingAmiConsole).expect("Giga Computing spec");
        assert!(matches!(spec, ConsoleSpec::IpmiSol { .. }));
    }
}
