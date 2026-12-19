// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

mod machine_info_provider;
mod nvos_update_manager;
mod rack_firmware_update_manager;
#[cfg(test)]
mod test_support;

pub mod component_common;
pub mod component_manager;
pub mod compute_tray_manager;
pub mod config;
pub mod core_component_manager;
pub mod credentials;
pub mod error;
pub mod firmware_inventory;
pub mod firmware_jobs;
pub mod mock;
pub mod nsm;
pub mod nv_switch_manager;
pub mod power_shelf_manager;
pub mod psm;
pub mod rms;
pub mod switch_endpoint;
pub mod tls;
pub mod types;

#[cfg(feature = "test-support")]
pub use machine_info_provider::TestMachineInfoProvider;
pub use machine_info_provider::{
    MachineInfoProvider, MachineLocationError, MachineLocationObservation, MachineLocationTarget,
};
pub use nvos_update_manager::{NvosUpdateManager, NvosUpdateRequest};
pub use rack_firmware_update_manager::{
    DeviceFirmwareExpectations, FirmwareComparisonInventory, FirmwareExpectation,
    FirmwareExpectationError, FirmwareExpectationStatus, RackFirmwareExpectationsRequest,
    RackFirmwareUpdateManager, RackFirmwareUpdateRequest,
};

pub mod proto {
    #[allow(clippy::enum_variant_names)]
    pub mod nsm {
        include!(concat!(env!("OUT_DIR"), "/nsm/v1.rs"));
    }
    #[allow(clippy::enum_variant_names)]
    pub mod psm {
        include!(concat!(env!("OUT_DIR"), "/psm/v1.rs"));
    }
}
