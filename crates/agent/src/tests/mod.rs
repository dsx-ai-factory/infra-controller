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
mod bootstrap_ca;
pub(crate) mod common;
pub(crate) use common::{respond, respond_then_stall_before_trailers};
mod full;
mod lldp_collector;
mod metrics;
mod polling;
mod service_vpc_ipam;
mod test_network_monitor;
mod upgrade;

#[test]
fn pretty_cmd_preserves_empty_and_multiple_arguments() {
    carbide_test_support::value_scenarios!(run = |arguments: &[&str]| {
        let mut command = std::process::Command::new("program");
        command.args(arguments);
        crate::pretty_cmd(&command)
    };
        "no arguments retains the trailing space" {
            &[][..] => "program ".to_string(),
        }
        "multiple arguments are separated by spaces" {
            &["first", "two words"][..] => "program first two words".to_string(),
        }
    );
}

#[tokio::test(start_paused = true)]
async fn bash_command_timeout_quotes_the_command_and_preserves_the_cause() {
    use crate::containerd::{BashCommand, Command};

    let error = BashCommand::new("/bin/sh")
        .args(vec!["-c", "exec /bin/sleep 60\n"])
        .run()
        .await
        .unwrap_err();
    assert_eq!(
        error.to_string(),
        r#"timeout while running command: "/bin/sh -c exec /bin/sleep 60\n""#,
    );
    assert!(
        error
            .downcast_ref::<tokio::time::error::Elapsed>()
            .is_some()
    );
}
