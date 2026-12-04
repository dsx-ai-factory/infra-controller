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

use chrono::{SecondsFormat, Utc};

use crate::ResourceResetType;
use crate::state::event_log::EventLog;

pub(crate) type IntegratedEventLog = EventLog<PowerLogEvent>;

pub(crate) struct PowerLogEvent {
    pub(crate) event: PowerEvent,
    pub(crate) message: &'static str,
    pub(crate) system_id: String,
}

impl EventLog<PowerLogEvent> {
    pub(crate) fn record_completed(&self, system_id: &str, reset_type: ResourceResetType) {
        let Some((event, message)) = completed_power_command(reset_type) else {
            return;
        };
        let created = Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true);
        self.append(
            PowerLogEvent {
                event,
                message,
                system_id: system_id.to_owned(),
            },
            &created,
        );
    }
}

pub(crate) enum PowerEvent {
    Reset,
    PowerRestored,
    PowerRemoved,
}

/// iLO records completed power transitions in its Integrated Event Log.
/// NICo uses these messages to confirm that a host restarted.
fn completed_power_command(reset_type: ResourceResetType) -> Option<(PowerEvent, &'static str)> {
    use ResourceResetType::*;

    match reset_type {
        GracefulRestart | ForceRestart | PowerCycle | FullPowerCycle => {
            Some((PowerEvent::Reset, "Server reset."))
        }
        On | ForceOn => Some((PowerEvent::PowerRestored, "Server power restored.")),
        GracefulShutdown | ForceOff => Some((PowerEvent::PowerRemoved, "Server power removed.")),
        _ => None,
    }
}
