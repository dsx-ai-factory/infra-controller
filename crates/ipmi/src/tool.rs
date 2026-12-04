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

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use carbide_secrets::credentials::{CredentialKey, CredentialReader, Credentials};
use carbide_utils::cmd::{CmdError, CmdResult, TokioCmd};
use eyre::eyre;

use crate::metrics::{IpmiCommand, count_ipmi_command};
use crate::{IPMITool, RestartError};

pub(super) struct IPMIToolImpl {
    instrumentation: carbide_instrument::Instrumentation,
    credential_reader: Arc<dyn CredentialReader>,
    attempts: u32,
}

impl IPMIToolImpl {
    pub(super) fn new(
        credential_reader: Arc<dyn CredentialReader>,
        attempts: Option<u32>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        IPMIToolImpl {
            instrumentation,
            credential_reader,
            attempts: attempts.unwrap_or(3),
        }
    }

    /// The `ipmitool` argument tail that runs `command`.
    fn command_args(command: IpmiCommand) -> &'static str {
        match command {
            IpmiCommand::ChassisPowerReset => "-I lanplus -C 17 chassis power reset",
            IpmiCommand::DpuLegacyPowerReset => "-I lanplus -C 17 raw 0x32 0xA1 0x01",
            IpmiCommand::BmcColdReset => "-I lanplus -C 17 bmc reset cold",
        }
    }

    fn connection_args(bmc_address: SocketAddr, username: &str) -> [String; 7] {
        [
            "-H".to_string(),
            bmc_address.ip().to_string(),
            "-p".to_string(),
            bmc_address.port().to_string(),
            "-U".to_string(),
            username.to_string(),
            "-E".to_string(),
        ]
    }
}

#[async_trait]
impl IPMITool for IPMIToolImpl {
    async fn restart_once(
        &self,
        bmc_address: SocketAddr,
        credential_key: &CredentialKey,
    ) -> Result<(), RestartError> {
        let credentials = self
            .credentials(credential_key)
            .await
            .map_err(RestartError::NotSent)?;
        // This deadline bounds one command. The controller can cancel it earlier.
        self.execute_ipmitool_command(
            IpmiCommand::ChassisPowerReset,
            bmc_address,
            &credentials,
            Some(Duration::from_secs(60)),
        )
        .await
        .map_err(classify_restart_error)?;
        Ok(())
    }

    async fn restart_with_credentials(
        &self,
        bmc_address: SocketAddr,
        credentials: &Credentials,
    ) -> Result<(), eyre::Report> {
        self.execute_ipmitool_command(
            IpmiCommand::ChassisPowerReset,
            bmc_address,
            credentials,
            None,
        )
        .await?;
        Ok(())
    }

    async fn bmc_cold_reset(
        &self,
        bmc_address: SocketAddr,
        credential_key: &CredentialKey,
    ) -> Result<(), eyre::Report> {
        let credentials = self.credentials(credential_key).await?;

        match self
            .execute_ipmitool_command(IpmiCommand::BmcColdReset, bmc_address, &credentials, None)
            .await
        {
            Ok(_) => Ok(()),
            Err(e) => Err(eyre::eyre!("{}", e.to_string())),
        }
    }

    async fn restart(
        &self,
        bmc_address: SocketAddr,
        legacy_boot: bool,
        credential_key: &CredentialKey,
    ) -> Result<(), eyre::Report> {
        let credentials = self.credentials(credential_key).await?;

        // A failed legacy command is counted by the runner. Fall back to standard chassis reset.
        if legacy_boot
            && self
                .execute_ipmitool_command(
                    IpmiCommand::DpuLegacyPowerReset,
                    bmc_address,
                    &credentials,
                    None,
                )
                .await
                .is_ok()
        {
            return Ok(());
        }
        self.restart_with_credentials(bmc_address, &credentials)
            .await
    }
}

impl IPMIToolImpl {
    async fn credentials(
        &self,
        credential_key: &CredentialKey,
    ) -> Result<Credentials, eyre::Report> {
        self.credential_reader
            .get_credentials(credential_key)
            .await
            .map_err(|e| {
                eyre!("secret engine getting credentials for key {credential_key:#?}: {e:#?}")
            })?
            .ok_or_else(|| eyre!("no credentials for key {credential_key:#?} found"))
    }

    async fn execute_ipmitool_command(
        &self,
        command: IpmiCommand,
        bmc_address: SocketAddr,
        credentials: &Credentials,
        single_attempt_deadline: Option<Duration>,
    ) -> CmdResult<String> {
        let (username, password) = match credentials {
            Credentials::UsernamePassword { username, password } => (username, password),
        };

        // cmd line args that are filled in from the db
        let mut args = Self::connection_args(bmc_address, username).to_vec();
        args.extend(Self::command_args(command).split(' ').map(str::to_owned));
        let cmd = TokioCmd::new("/usr/bin/ipmitool")
            .args(&args)
            .attempts(self.attempts);

        tracing::info!(command = ?cmd, "Running IPMI command");
        let cmd = cmd.env("IPMITOOL_PASSWORD", password);
        let result = run_ipmitool(cmd, single_attempt_deadline).await;
        count_ipmi_command(command, &result, &self.instrumentation);
        result
    }
}

/// Only a failed spawn proves that this attempt could not have sent a reset.
fn classify_restart_error(error: CmdError) -> RestartError {
    match error {
        CmdError::RunError(..) => RestartError::NotSent(error.into()),
        _ => RestartError::Uncertain(error.into()),
    }
}

/// Cancellation requests termination of the local process. Tokio reaps it in the
/// background on a best-effort basis. An accepted BMC reset still needs reconciliation.
async fn run_ipmitool(
    command: TokioCmd,
    single_attempt_deadline: Option<Duration>,
) -> CmdResult<String> {
    let command = command.kill_on_drop(true);
    let Some(deadline) = single_attempt_deadline else {
        return command.output().await;
    };

    tokio::time::timeout(deadline, command.attempts(1).output())
        .await
        .map_err(|error| {
            CmdError::TokioRunError("ipmitool chassis power reset".into(), error.to_string())
        })?
}

#[cfg(test)]
mod test {
    use std::net::SocketAddr;
    use std::sync::Arc;

    use carbide_secrets::credentials::Credentials;
    use carbide_secrets::test_support::credentials::TestCredentialManager;

    /// A failed result must not repeat a mutation, even when the command requests retries.
    #[cfg(unix)]
    #[tokio::test]
    async fn durable_reset_runs_one_process() {
        // Zero would otherwise run no process; three would replay a failed mutation.
        for configured_attempts in [0, 3] {
            let dir = tempfile::tempdir().unwrap();
            let calls = dir.path().join("calls");
            let command = carbide_utils::cmd::TokioCmd::new("/bin/sh")
                .args([
                    "-c",
                    "printf x >> \"$1\"; exit 1",
                    "ipmi-fixture",
                    calls.to_str().unwrap(),
                ])
                .attempts(configured_attempts);
            let error = super::run_ipmitool(command, Some(std::time::Duration::from_secs(5)))
                .await
                .unwrap_err();
            assert!(matches!(
                super::classify_restart_error(error),
                crate::RestartError::Uncertain(_)
            ));
            assert_eq!(std::fs::read(calls).unwrap(), b"x");
        }
    }

    /// A missing executable proves non-delivery; unlike a failed child, it can clear
    /// the new attempt marker without losing an earlier attempt's restart evidence.
    #[tokio::test]
    async fn durable_reset_spawn_failure_is_not_sent() {
        let dir = tempfile::tempdir().unwrap();
        let command = carbide_utils::cmd::TokioCmd::new(dir.path().join("missing-ipmitool"));
        let error = super::run_ipmitool(command, Some(std::time::Duration::from_secs(5)))
            .await
            .unwrap_err();
        assert!(matches!(
            super::classify_restart_error(error),
            crate::RestartError::NotSent(_)
        ));
    }

    /// On a live runtime, observe the child disappear before its natural exit.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn ipmitool_is_reaped_after_cancellation_or_a_reset_deadline() {
        use std::time::Duration;

        for (case, cancel, deadline) in [
            ("ordinary cancellation", true, None),
            (
                "single-attempt cancellation",
                true,
                Some(Duration::from_secs(60)),
            ),
            (
                "single-attempt deadline",
                false,
                Some(Duration::from_secs(3)),
            ),
        ] {
            let started = std::time::Instant::now();
            // Eight seconds independently bounds this proof; the fixture exits naturally at 30.
            tokio::time::timeout(Duration::from_secs(8), async {
                let dir = tempfile::tempdir().unwrap();
                let pid_file = dir.path().join("pid");
                let command = carbide_utils::cmd::TokioCmd::new("/bin/sh").args([
                    "-c", "printf '%s' \"$$\" > \"$1\"; exec sleep 30",
                    "ipmi-fixture", pid_file.to_str().unwrap(),
                ]);
                let mut attempt = Box::pin(super::run_ipmitool(command, deadline));
                let pid = tokio::select! {
                    // A delayed test poll can observe both the marker and deadline at once.
                    // Prefer the recorded start before judging how the command ended.
                    biased;
                    pid = async {
                        loop {
                            if let Ok(text) = std::fs::read_to_string(&pid_file)
                                && let Ok(pid) = text.parse::<u32>()
                                && let Ok(name) = std::fs::read_to_string(format!("/proc/{pid}/comm"))
                                && name.trim_end() == "sleep"
                            {
                                break pid;
                            }
                            tokio::time::sleep(Duration::from_millis(10)).await;
                        }
                    } => pid,
                    result = &mut attempt => panic!("command ended before its start marker: {result:?}"),
                };
                let proc = std::path::PathBuf::from(format!("/proc/{pid}"));
                if cancel {
                    drop(attempt);
                } else {
                    let error = attempt.await.expect_err("the command must time out");
                    assert!(matches!(error, carbide_utils::cmd::CmdError::TokioRunError(_, _)), "{case}: {error}");
                    assert!(matches!(super::classify_restart_error(error), crate::RestartError::Uncertain(_)), "{case}");
                }
                while proc.try_exists().unwrap() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            }).await.unwrap_or_else(|_| panic!("{case}: the process did not disappear"));
            assert!(
                started.elapsed() < Duration::from_secs(30),
                "{case}: the fixture could have exited naturally"
            );
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ordinary_command_can_succeed_on_retry() {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("first-attempt");
        let command = carbide_utils::cmd::TokioCmd::new("/bin/sh")
            .args([
                "-c",
                r#"if [ -e "$1" ]; then printf ready; else printf discarded; touch "$1"; exit 1; fi"#,
                "ipmi-fixture",
                marker.to_str().unwrap(),
            ])
            .attempts(2);
        assert_eq!(super::run_ipmitool(command, None).await.unwrap(), "ready");
    }

    #[test]
    fn test_ipmitool_new() {
        let cp = Arc::new(TestCredentialManager::new(Credentials::UsernamePassword {
            username: "user".to_string(),
            password: "password".to_string(),
        }));
        let tool =
            super::IPMIToolImpl::new(cp, Some(1), carbide_instrument::Instrumentation::noop());

        assert_eq!(tool.attempts, 1);
    }

    #[test]
    fn connection_args_include_non_default_port() {
        assert_eq!(
            super::IPMIToolImpl::connection_args(
                "[2001:db8::1]:1623".parse::<SocketAddr>().unwrap(),
                "admin",
            ),
            ["-H", "2001:db8::1", "-p", "1623", "-U", "admin", "-E"]
        );
    }
}
