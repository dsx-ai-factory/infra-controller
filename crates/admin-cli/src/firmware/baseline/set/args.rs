/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::path::PathBuf;

use bmc_vendor::BMCVendor;
use carbide_uuid::device::DeviceId;
use carbide_uuid::rack::{RackId, RackProfileId};
use clap::{ArgGroup, Parser, ValueEnum};
use rpc::forge::FirmwareBaselineVendorModel;
use rpc::forge::firmware_baseline_scope::Scope;

use super::super::output::format_scope;

#[derive(Parser, Debug)]
#[command(
    group(
        ArgGroup::new("scope")
            .required(true)
            .multiple(false)
            .args(["rack_profile_id", "rack_id", "device_id", "vendor"])
    ),
    override_usage = "nico-admin-cli firmware baseline set [OPTIONS] --manifest-file <PATH> \
    <--rack-profile-id <ID>|--rack-id <ID>|--device-id <ID>|--vendor <VENDOR> --model <MODEL>>",
    long_about = "\
Store a source-of-truth (SOT) firmware manifest as a baseline and assign it \
to a scope. The manifest must contain exactly one milestone and at least one \
supported board with a version.

Pass exactly one scope: --rack-profile-id, --rack-id, --device-id, or \
--vendor with --model. The rack profile, rack, or device must exist. A vendor \
and model can be assigned before any host matches.

Assignment is per device type. A rack or rack profile is assigned every type \
that has a board with a version in the manifest; other types keep their \
earlier assignment. A device is assigned only its own type, and a vendor and \
model only the compute type. For those two scopes, the command fails with \
INVALID_ARGUMENT if the manifest has no board with a version for that type.

When determining which baseline applies to a device, the narrowest assignment \
wins: device, then rack, then rack profile. For host machines outside racks: \
device, then vendor and model. A LenovoAMI host uses a LenovoAMI assignment \
for its model before a Lenovo one.

The output lists narrower assignments that still win over this one as \
overriding assignments. Only device types this command assigned are checked; \
types reported as Kept are not.

Repeating the command leaves an assignment unchanged while it still points \
to that baseline. If an intervening command assigned a different baseline \
to the same scope and device type, the repeat replaces that assignment.

The baseline ID is the product name and the milestone name, joined by an \
underscore. For the same baseline ID, Core compares the product name, \
milestone name, and normalized BoardSKUs, including artifact locations. \
Differences in JSON formatting, object key order, Tests, and Tags leave the \
comparison unchanged. Core keeps the original stored manifest when the \
comparison matches and returns ALREADY_EXISTS when it differs.

The output reports one row per device type the scope has a baseline for, in \
compute, switch, power shelf order. Set: the scope had no baseline for this \
type. Replaced: the scope used another baseline, shown as Previous Baseline. \
Unchanged: the scope already used this baseline. Kept: the manifest has no \
board with a version for this type, so the earlier baseline stays.

Put --format ascii-table (default), csv, json, or yaml and --output PATH before \
the firmware subcommand. JSON/YAML prints one object with baseline_id, \
assignments, overriding_assignments, and warnings; empty lists are kept. The \
top-level baseline_id is the submitted baseline; a Kept row's baseline_id is \
the earlier one. previous_baseline_id is null except for Replaced. The ASCII \
table prints the baseline ID, the assignments, any overriding assignments, and \
any warnings. CSV prints one table with Section, Scope, Device Type, Change, \
Baseline, Previous Baseline, Stored Baseline, and Warnings columns. Section is \
Assignment or Overriding Assignment, cells that do not apply are empty, and \
Stored Baseline and Warnings repeat on every row. Output defaults to stdout. \
--output requires a path that does not exist and creates the file before the \
operation, even if it later fails. If you retry after an output failure, use \
stdout or a new path.

To look up IDs, run nico-admin-cli rack profile list, rack list, switch list, \
power-shelf list, or machine show --hosts. After the command succeeds, check \
the assignments and warnings in the output.",
    after_long_help = "\
EXAMPLES:

Assign a firmware baseline to a rack profile:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --rack-profile-id NVL72

Assign a firmware baseline to one rack:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --rack-id 12345678-1234-5678-90ab-cdef01234567

Assign a firmware baseline to one device:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --device-id fm100ht038bg3qsho433vkg684heguv282qaggmrsh2ugn1qk096n2c6hcg

Assign a firmware baseline to host machines outside racks by vendor and model:
    $ nico-admin-cli firmware baseline set --manifest-file ./firmware-sot.json \
    --vendor dell --model \"PowerEdge R760\"

Assign a firmware baseline and print the result as JSON:
    $ nico-admin-cli --format json firmware baseline set \
    --manifest-file ./firmware-sot.json --rack-profile-id NVL72

"
)]
pub(crate) struct Args {
    #[arg(
        long,
        value_name = "PATH",
        help = "Path to the source-of-truth (SOT) firmware manifest JSON file. Format: \
            https://github.com/dsx-ai-factory/infra-controller/blob/main/docs/operations/firmware-updates/rack-component-firmware.md#sot-firmware-object-json"
    )]
    manifest_file: PathBuf,

    #[arg(
        long,
        value_name = "ID",
        help = "Assign to devices in racks with this profile"
    )]
    rack_profile_id: Option<RackProfileId>,

    #[arg(long, value_name = "ID", help = "Assign to devices in this rack")]
    rack_id: Option<RackId>,

    #[arg(
        long,
        value_name = "ID",
        help = "Assign to one host machine, switch, or power shelf"
    )]
    device_id: Option<DeviceId>,

    #[arg(long, requires = "model", help = vendor_help())]
    vendor: Option<String>,

    #[arg(
        long,
        requires = "vendor",
        conflicts_with_all = ["rack_profile_id", "rack_id", "device_id"],
        help = "Model reported by the BMC, for host machines outside racks (requires --vendor)"
    )]
    model: Option<String>,
}

impl Args {
    pub(super) fn into_parts(self) -> (PathBuf, Scope, String) {
        let scope = if let Some(id) = self.rack_profile_id {
            Scope::RackProfileId(id)
        } else if let Some(id) = self.rack_id {
            Scope::RackId(id)
        } else if let Some(id) = self.device_id {
            Scope::DeviceId(id)
        } else if let (Some(vendor), Some(model)) = (self.vendor, self.model) {
            Scope::VendorModel(FirmwareBaselineVendorModel { vendor, model })
        } else {
            unreachable!("clap ArgGroup requires exactly one scope");
        };
        let description = format_scope(&scope);
        (self.manifest_file, scope, description)
    }
}

fn vendor_help() -> String {
    // Core rejects `unknown`.
    let vendors: Vec<String> = BMCVendor::value_variants()
        .iter()
        .filter(|vendor| **vendor != BMCVendor::Unknown)
        .map(ToString::to_string)
        .collect();
    format!(
        "Vendor of host machines outside racks: {} (requires --model)",
        vendors.join(", ")
    )
}
