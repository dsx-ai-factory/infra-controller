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

use prettytable::{Cell, Row, Table};
use rpc::admin_cli::OutputFormat;
use rpc::forge::{Metadata, PublicIp, PublicIpState};
use serde::Serialize;

use crate::errors::CarbideCliResult;
use crate::{async_write, async_write_table_as_csv, async_writeln};

#[derive(Debug, Serialize)]
pub(super) struct PublicIpView {
    id: Option<String>,
    vpc_id: Option<String>,
    address: Option<String>,
    target_instance_id: Option<String>,
    release_with_instance: Option<bool>,
    state: Option<String>,
    message: Option<String>,
    version: String,
    metadata: Option<Metadata>,
    created_at: Option<String>,
    updated_at: Option<String>,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
pub(super) enum PublicIpOutput {
    One(PublicIpView),
    Many(Vec<PublicIpView>),
}

impl PublicIpOutput {
    pub(super) fn one(public_ip: PublicIp) -> Self {
        Self::One(public_ip.into())
    }

    pub(super) fn many(public_ips: Vec<PublicIp>) -> Self {
        Self::Many(public_ips.into_iter().map(Into::into).collect())
    }

    fn as_slice(&self) -> &[PublicIpView] {
        match self {
            Self::One(public_ip) => std::slice::from_ref(public_ip),
            Self::Many(public_ips) => public_ips.as_slice(),
        }
    }

    fn table(&self) -> Table {
        let mut table = Table::new();
        table.set_titles(Row::new(
            [
                "PublicIpId",
                "VPC ID",
                "Address",
                "Target Instance",
                "Release With Instance",
                "State",
                "Message",
                "Version",
                "Name",
            ]
            .into_iter()
            .map(Cell::new)
            .collect(),
        ));

        for public_ip in self.as_slice() {
            table.add_row(Row::new(
                public_ip
                    .row_values()
                    .iter()
                    .map(|value| Cell::new(value))
                    .collect(),
            ));
        }

        table
    }

    pub(super) async fn write(
        &self,
        format: &OutputFormat,
        output_file: &mut Box<dyn tokio::io::AsyncWrite + Unpin>,
    ) -> CarbideCliResult<()> {
        match format {
            OutputFormat::Json => {
                async_writeln!(output_file, "{}", serde_json::to_string_pretty(self)?)?
            }
            OutputFormat::Yaml => async_write!(output_file, "{}", serde_yaml::to_string(self)?)?,
            OutputFormat::AsciiTable => async_write!(output_file, "{}", self.table())?,
            OutputFormat::Csv => async_write_table_as_csv!(output_file, self.table())?,
        }

        Ok(())
    }
}

impl PublicIpView {
    fn row_values(&self) -> Vec<String> {
        let name = self
            .metadata
            .as_ref()
            .map(|metadata| metadata.name.clone())
            .unwrap_or_default();

        vec![
            self.id.clone().unwrap_or_default(),
            self.vpc_id.clone().unwrap_or_default(),
            self.address.clone().unwrap_or_default(),
            self.target_instance_id
                .clone()
                .unwrap_or_else(|| "NA".to_string()),
            self.release_with_instance
                .map_or_else(|| "NA".to_string(), |release| release.to_string()),
            self.state.clone().unwrap_or_else(|| "NA".to_string()),
            self.message.clone().unwrap_or_default(),
            self.version.clone(),
            name,
        ]
    }
}

impl From<PublicIp> for PublicIpView {
    fn from(public_ip: PublicIp) -> Self {
        let (vpc_id, address, target_instance_id, release_with_instance) = match public_ip.config {
            Some(config) => (
                config.vpc_id.map(|vpc_id| vpc_id.to_string()),
                Some(config.address),
                config
                    .target_instance_id
                    .map(|instance_id| instance_id.to_string()),
                Some(config.release_with_instance),
            ),
            None => (None, None, None, None),
        };
        let (state, message) = match public_ip.status {
            Some(status) => (Some(state_name(status.state)), Some(status.message)),
            None => (None, None),
        };

        Self {
            id: public_ip.id.map(|id| id.to_string()),
            vpc_id,
            address,
            target_instance_id,
            release_with_instance,
            state,
            message,
            version: public_ip.version,
            metadata: public_ip.metadata,
            created_at: public_ip.created_at.map(|time| time.to_string()),
            updated_at: public_ip.updated_at.map(|time| time.to_string()),
        }
    }
}

fn state_name(value: i32) -> String {
    match PublicIpState::try_from(value) {
        Ok(PublicIpState::Pending) => "pending".to_string(),
        Ok(PublicIpState::Ready) => "ready".to_string(),
        Ok(PublicIpState::Error) => "error".to_string(),
        Ok(PublicIpState::Deleting) => "deleting".to_string(),
        Ok(PublicIpState::Unspecified) => "unspecified".to_string(),
        Err(_) => format!("unknown ({value})"),
    }
}
