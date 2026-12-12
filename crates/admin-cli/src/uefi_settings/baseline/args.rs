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

use std::path::PathBuf;

use clap::{ArgGroup, Args, Parser};
use serde_json::Value;

use crate::cfg::dispatch::Dispatch;

#[derive(Dispatch, Parser, Debug)]
pub(crate) enum Cmd {
    #[clap(about = "List every stored UEFI settings baseline")]
    List(List),
    #[clap(about = "Show the UEFI settings baseline for one hardware class")]
    Get(Get),
    #[clap(about = "List the UEFI settings NICo's drivers own on a hardware class")]
    Fixed(Fixed),
    #[clap(about = "Store a UEFI settings baseline for a hardware class")]
    Create(Create),
    #[clap(about = "Replace the settings of a stored UEFI settings baseline")]
    Update(Update),
    #[clap(about = "Remove the UEFI settings baseline for a hardware class")]
    Delete(Delete),
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Setting {
    pub(super) name: String,
    pub(super) value: Value,
}

pub(super) fn parse_setting(text: &str) -> Result<Setting, String> {
    let (name, value) = text
        .split_once('=')
        .ok_or_else(|| format!("expected NAME=VALUE, got '{text}'"))?;
    let value = match value {
        "true" => Value::Bool(true),
        "false" => Value::Bool(false),
        _ => value
            .parse::<i64>()
            .map(Value::from)
            .unwrap_or_else(|_| Value::String(value.to_string())),
    };
    Ok(Setting {
        name: name.to_string(),
        value,
    })
}

#[derive(Args, Debug)]
#[clap(group(
    ArgGroup::new("settings")
        .required(true)
        .args(["set", "file"]),
))]
pub(crate) struct Settings {
    #[clap(
        long,
        value_name = "NAME=VALUE",
        value_parser = parse_setting,
        help = "One setting of the baseline. Repeatable. true and false are sent \
                as booleans, an integer as a number, anything else as a string. \
                Exactly one of --set and --file is required"
    )]
    pub(super) set: Vec<Setting>,
    #[clap(
        long,
        value_name = "PATH",
        help = "JSON file holding one object of setting name to value, each a \
                string, a boolean or an integer. Exactly one of --set and --file \
                is required"
    )]
    pub(super) file: Option<PathBuf>,
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

List the stored baselines with the version each update takes:
    $ nico-admin-cli uefi-settings baseline list

")]
pub(crate) struct List {}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Show the baseline for SR675 V3 servers:
    $ nico-admin-cli uefi-settings baseline get lenovo_thinksystem-sr675-v3

")]
pub(crate) struct Get {
    #[clap(help = "Hardware class the baseline is keyed to")]
    pub(super) hardware_class: String,
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

List the settings NICo's drivers own on SR675 V3 servers, which no baseline can set:
    $ nico-admin-cli uefi-settings baseline fixed lenovo_thinksystem-sr675-v3

")]
pub(crate) struct Fixed {
    #[clap(help = "Hardware class to list. One of the classes exploration records")]
    pub(super) hardware_class: String,
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Store a baseline from flags:
    $ nico-admin-cli uefi-settings baseline create lenovo_thinksystem-sr675-v3 \
    --set Memory_NUMANodesPerSocket=NPS4 --set Processors_SMT=false

Store a baseline from a JSON file, which keeps a value such as \"true\" a string:
    $ nico-admin-cli uefi-settings baseline create lenovo_thinksystem-sr675-v3 \
    --file ./baseline.json

")]
pub(crate) struct Create {
    #[clap(help = "Hardware class the baseline is keyed to. One of the classes \
                exploration records")]
    pub(super) hardware_class: String,
    #[clap(flatten)]
    pub(super) settings: Settings,
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Replace every setting from flags:
    $ nico-admin-cli uefi-settings baseline update lenovo_thinksystem-sr675-v3 \
    --set Memory_NUMANodesPerSocket=NPS4 --set Processors_SMT=false

Replace every setting from a JSON file, failing if someone else wrote first:
    $ nico-admin-cli uefi-settings baseline update lenovo_thinksystem-sr675-v3 \
    --file ./baseline.json --if-version-match V7-T1789080000000000

")]
pub(crate) struct Update {
    #[clap(help = "Hardware class the baseline is keyed to")]
    pub(super) hardware_class: String,
    #[clap(flatten)]
    pub(super) settings: Settings,
    #[clap(
        long,
        help = "Apply only if the stored version still matches this. Omitted \
                applies to whatever is stored now"
    )]
    pub(super) if_version_match: Option<String>,
}

#[derive(Parser, Debug)]
#[command(after_long_help = "\
EXAMPLES:

Remove a baseline:
    $ nico-admin-cli uefi-settings baseline delete lenovo_thinksystem-sr675-v3

Remove a baseline, failing if someone else wrote first:
    $ nico-admin-cli uefi-settings baseline delete lenovo_thinksystem-sr675-v3 \
    --if-version-match V7-T1789080000000000

")]
pub(crate) struct Delete {
    #[clap(help = "Hardware class the baseline is keyed to")]
    pub(super) hardware_class: String,
    #[clap(
        long,
        help = "Apply only if the stored version still matches this. Omitted \
                applies to whatever is stored now"
    )]
    pub(super) if_version_match: Option<String>,
}
