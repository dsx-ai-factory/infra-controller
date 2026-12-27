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

use ::rpc::forge as forgerpc;
use ::rpc::forge::set_nv_link_logical_partition_multicast_groups_limit_request::Scope;
use carbide_uuid::nvlink::NvLinkLogicalPartitionId;
use carbide_uuid::rack::RackId;
use clap::{ArgGroup, Parser};

#[derive(Parser, Debug)]
// Inherited output flags are accepted but have no effect on writes.
#[command(defer = |cmd| cmd.mut_args(|arg| match arg.get_id().as_str() {
    "extended" | "sort_by" => arg.hide(true),
    _ => arg,
}))]
#[command(group(ArgGroup::new("scope").required(true).args(["rack", "chassis_serial"])))]
#[command(group(ArgGroup::new("value").required(true).args(["limit", "clear"])))]
#[command(after_long_help = "\
EXAMPLES:

Give a logical partition's new physical partitions on one rack 1020 multicast groups:
    $ nico-admin-cli logical-partition set-multicast-limit \
    --id 12345678-1234-5678-90ab-cdef01234567 --rack rack-01 --limit 1020

Do the same where hosts have no rack ID, by GPU chassis serial:
    $ nico-admin-cli logical-partition set-multicast-limit \
    --id 12345678-1234-5678-90ab-cdef01234567 --chassis-serial 1821220000001 --limit 1020

Clear a rack's override:
    $ nico-admin-cli logical-partition set-multicast-limit \
    --id 12345678-1234-5678-90ab-cdef01234567 --rack rack-01 --clear

")]
pub(crate) struct Args {
    /// ID of the logical partition.
    #[clap(long)]
    pub(super) id: NvLinkLogicalPartitionId,
    /// Rack the override applies to. Use it for hosts that have a rack ID. Setting
    /// an override fails with `NotFound` unless the rack has an active rack record
    /// or a machine with that rack ID.
    #[clap(long, value_parser = parse_rack_id)]
    pub(super) rack: Option<RackId>,
    /// GPU chassis serial the override applies to. Use it for hosts without a rack
    /// ID; hosts with one use their rack's override. Setting an override fails with
    /// `NotFound` unless the chassis has an NMX-C endpoint.
    #[clap(long, value_parser = parse_non_blank)]
    pub(super) chassis_serial: Option<String>,
    /// Override for physical partitions created from now on: a multiple of 4, at
    /// most 1024. 0 is an explicit override. Running partitions keep their limit
    /// until recreated with `nvl-partition recreate`.
    #[clap(long, value_parser = parse_multicast_groups_limit)]
    pub(super) limit: Option<u32>,
    /// Remove this rack's or chassis's override. A new physical partition can still
    /// get another participating rack's or chassis's override; with none, it
    /// requests the default of 56 multicast groups and retries with 0 if the NVLink
    /// domain lacks resources. Works whether or not NICo still knows the rack or
    /// chassis.
    #[clap(long)]
    pub(super) clear: bool,
}

/// The most multicast groups an NVL72 NVLink domain has. The API enforces the
/// same bound; checking it here makes a bad value a usage error.
const MAX_MULTICAST_GROUPS_LIMIT: u32 = 1024;

/// Rejects empty and whitespace-only values, which the API would reject anyway.
fn parse_non_blank(value: &str) -> Result<String, String> {
    if value.trim().is_empty() {
        return Err("must not be empty or only whitespace".to_string());
    }
    Ok(value.to_string())
}

fn parse_rack_id(value: &str) -> Result<RackId, String> {
    parse_non_blank(value).map(|value| RackId::from(value.as_str()))
}

fn parse_multicast_groups_limit(value: &str) -> Result<u32, String> {
    let limit: u32 = value
        .parse()
        .map_err(|error| format!("not a whole number: {error}"))?;
    if !limit.is_multiple_of(4) || limit > MAX_MULTICAST_GROUPS_LIMIT {
        return Err(format!(
            "must be a multiple of 4 and at most {MAX_MULTICAST_GROUPS_LIMIT}"
        ));
    }
    Ok(limit)
}

impl Args {
    /// The rack or chassis the limit applies to, as the command describes it.
    pub(super) fn scope_description(&self) -> String {
        match (&self.rack, &self.chassis_serial) {
            (Some(rack), _) => format!("rack {rack}"),
            (None, Some(serial)) => format!("chassis {serial}"),
            (None, None) => String::new(),
        }
    }
}

impl From<Args> for forgerpc::SetNvLinkLogicalPartitionMulticastGroupsLimitRequest {
    fn from(args: Args) -> Self {
        let scope = match (args.rack, args.chassis_serial) {
            (Some(rack_id), _) => Some(Scope::RackId(rack_id)),
            (None, Some(serial)) => Some(Scope::ChassisSerial(serial)),
            (None, None) => None,
        };
        Self {
            id: Some(args.id),
            multicast_groups_limit: args.limit,
            scope,
        }
    }
}

#[cfg(test)]
mod tests {
    use clap::error::ErrorKind;

    use super::*;

    #[test]
    fn limit_outside_the_allowed_values_is_a_usage_error() {
        for (limit, expect) in [
            ("1020", Ok(Some(1020))),
            ("0", Ok(Some(0))),
            ("1022", Err(ErrorKind::ValueValidation)),
            ("1028", Err(ErrorKind::ValueValidation)),
            ("many", Err(ErrorKind::ValueValidation)),
        ] {
            let parsed = Args::try_parse_from([
                "set-multicast-limit",
                "--id",
                "12345678-1234-5678-90ab-cdef01234567",
                "--rack",
                "rack-01",
                "--limit",
                limit,
            ])
            .map(|args| args.limit)
            .map_err(|error| error.kind());
            assert_eq!(parsed, expect, "--limit {limit}");
        }
    }

    #[test]
    fn blank_scope_is_a_usage_error() {
        for (flag, value, expect) in [
            ("--rack", "rack-01", Ok(())),
            ("--rack", " ", Err(ErrorKind::ValueValidation)),
            ("--chassis-serial", "1821220000001", Ok(())),
            ("--chassis-serial", "\t", Err(ErrorKind::ValueValidation)),
            ("--chassis-serial", "", Err(ErrorKind::ValueValidation)),
        ] {
            let parsed = Args::try_parse_from([
                "set-multicast-limit",
                "--id",
                "12345678-1234-5678-90ab-cdef01234567",
                flag,
                value,
                "--clear",
            ])
            .map(|_| ())
            .map_err(|error| error.kind());
            assert_eq!(parsed, expect, "{flag} {value:?}");
        }
    }
}
