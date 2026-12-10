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

use clap::error::ErrorKind;
use clap::{CommandFactory, Parser};
use mac_address::MacAddress;
use uuid::Uuid;

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Delete an expected machine by BMC MAC address:
    $ nico-admin-cli expected-machine delete 00:11:22:33:44:55

Delete an expected machine by id:
    $ nico-admin-cli expected-machine delete --id 12345678-1234-5678-90ab-cdef01234567

Delete an expected machine even if a machine or explored endpoint still exists for its BMC MAC:
    $ nico-admin-cli expected-machine delete 00:11:22:33:44:55 \
    --allow-delete-with-actual-inventory

")]
pub(crate) struct Args {
    #[clap(
        help = "BMC MAC address of the expected machine to delete. Provide exactly one of this address or --id."
    )]
    bmc_mac_address: Option<MacAddress>,

    #[clap(
        long,
        help = "ID (UUID) of the expected machine to delete. Provide exactly one of this ID or the BMC MAC address."
    )]
    id: Option<Uuid>,

    #[clap(
        long,
        help = "Allow removal even if a machine or explored endpoint still exists for the BMC MAC."
    )]
    allow_delete_with_actual_inventory: bool,
}

impl TryFrom<Args> for ::rpc::forge::ExpectedMachineRequest {
    type Error = clap::Error;

    fn try_from(args: Args) -> Result<Self, Self::Error> {
        let error = |kind, message: &str| {
            Args::command()
                .bin_name("nico-admin-cli expected-machine delete")
                .error(kind, message)
        };
        match (args.bmc_mac_address, args.id) {
            (Some(_), Some(_)) => Err(error(
                ErrorKind::ArgumentConflict,
                "cannot specify both a BMC MAC address and --id; provide only one",
            )),
            (None, None) => Err(error(
                ErrorKind::MissingRequiredArgument,
                "must specify either a BMC MAC address or --id",
            )),
            (None, Some(id)) => Ok(Self {
                bmc_mac_address: String::new(),
                id: Some(::rpc::common::Uuid {
                    value: id.to_string(),
                }),
                allow_delete_with_actual_inventory: args.allow_delete_with_actual_inventory,
            }),
            (Some(mac), None) => Ok(Self {
                bmc_mac_address: mac.to_string(),
                id: None,
                allow_delete_with_actual_inventory: args.allow_delete_with_actual_inventory,
            }),
        }
    }
}
