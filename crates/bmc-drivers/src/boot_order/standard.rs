/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

//! Standard Redfish boot control.

use async_trait::async_trait;
use bmc_platform::{
    BootInterfaceSelector, BootOrder, BootOrderEntry, BootOrderStatus, CurrentBootOrder,
    DriverOutcome, OpCx, PlatformError,
};
use nv_redfish::core::Bmc;
use nv_redfish::schema::computer_system::BootUpdate;

use crate::boot_order::support::{RedfishBootOrderExt as _, boot_order};

/// DMTF boot override on the live system resource.
///
/// Ordering the boot interface first depends on how each platform names its
/// boot options, so only vendor drivers configure or check it.
pub(crate) struct StandardBootOrder;

#[async_trait]
impl<B: Bmc> BootOrder<B> for StandardBootOrder {
    fn standard(&self) -> &dyn BootOrder<B> {
        self
    }

    async fn status(
        &self,
        _cx: &OpCx<'_, B>,
        _selector: &BootInterfaceSelector,
    ) -> Result<BootOrderStatus, PlatformError> {
        Err(PlatformError::Unsupported)
    }

    /// The system's `Boot.BootOrder`; entries stay unresolved on a system
    /// that lists no boot options.
    async fn current(&self, cx: &OpCx<'_, B>) -> Result<CurrentBootOrder, PlatformError> {
        let order = boot_order(cx.system().await?);
        let options = match cx.boot_options().await {
            Err(PlatformError::Unsupported) => Vec::new(),
            options => options?,
        };
        Ok(CurrentBootOrder {
            entries: BootOrderEntry::resolve(&order, &options),
            oem: Vec::new(),
        })
    }

    async fn set_override(
        &self,
        cx: &OpCx<'_, B>,
        override_setting: &BootUpdate,
    ) -> Result<DriverOutcome, PlatformError> {
        cx.set_system_boot_override(override_setting, false).await
    }

    async fn configure(
        &self,
        _cx: &OpCx<'_, B>,
        _selector: &BootInterfaceSelector,
    ) -> Result<DriverOutcome, PlatformError> {
        Err(PlatformError::Unsupported)
    }
}
