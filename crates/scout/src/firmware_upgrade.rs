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

use std::ffi::OsString;
use std::fmt::Write;
use std::time::Duration;

use carbide_instrument::Instrumentation;
use libmlx::firmware::error::{AttemptError, AttemptFailure};
use libmlx::firmware::operation::{DirectMlxClaim, SupervisorConfig};
use libmlx::runner::FirmwareToolExecutor;
use libmlx::runner::command_builder::CommandSpec;
use rpc::scout_firmware_upgrade::ScoutFirmwareUpgradeTask as FirmwareUpgradeTask;

use crate::firmware_staging::{FirmwareStaging, LoggableFirmwareUrl};
use crate::metrics::FirmwareDownloadKind;

const SCRIPT_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30);

mod receipt;
pub(super) use receipt::ScriptPoll;

fn firmware_task_text_context(value: &str, task: &FirmwareUpgradeTask) -> String {
    let urls: Vec<_> = task
        .script
        .iter()
        .chain(&task.file_artifacts)
        .map(|artifact| LoggableFirmwareUrl::new(&artifact.url))
        .collect();
    LoggableFirmwareUrl::redact_all(value, &urls)
}

/// Name the configured location without turning a redacted URL into a nonexistent path.
fn claim_location(root: &std::path::Path, task: &FirmwareUpgradeTask) -> String {
    if let Some(root) = root.to_str()
        && firmware_task_text_context(root, task) == root
    {
        return root.to_owned();
    }
    format!(
        "MLX_FIRMWARE_STATE_DIRECTORY (default {})",
        SupervisorConfig::default().state_directory.display()
    )
}

/// Preserve the original I/O cause unless formatting it would reveal a task credential.
pub(super) fn redact_receipt_error(
    error: std::io::Error,
    task: &FirmwareUpgradeTask,
) -> std::io::Error {
    let message = error.to_string();
    let safe = firmware_task_text_context(&message, task);
    if safe == message {
        error
    } else {
        std::io::Error::new(error.kind(), safe)
    }
}

// FirmwareUpgradeResult captures the outcome of a firmware upgrade execution.
#[derive(Clone, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct FirmwareUpgradeResult {
    pub(super) success: bool,
    pub(super) exit_code: i32,
    pub(super) stdout: String,
    pub(super) stderr: String,
    pub(super) error: String,
}

impl FirmwareUpgradeResult {
    fn failure(error: impl std::fmt::Display) -> Self {
        Self {
            success: false,
            exit_code: -1,
            stdout: String::new(),
            stderr: String::new(),
            error: format!("firmware upgrade failed: {error}"),
        }
    }

    fn bounded(&self) -> Self {
        let limit = crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE;
        Self {
            success: self.success,
            exit_code: self.exit_code,
            stdout: crate::truncate(&self.stdout, limit),
            stderr: crate::truncate(&self.stderr, limit),
            error: crate::truncate(&self.error, limit),
        }
    }

    /// Reserve part of the error field for cleanup even when the original cause fills it.
    fn with_cleanup_diagnostic(&self, diagnostic: &str) -> Self {
        let error = if self.error.is_empty() {
            diagnostic.to_owned()
        } else {
            let limit = crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE;
            let cleanup = crate::truncate(diagnostic, limit / 2);
            let cause = crate::truncate(&self.error, limit - cleanup.len() - 2);
            format!("{cause}; {cleanup}")
        };
        Self {
            error: crate::truncate(&error, crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE),
            ..self.clone()
        }
    }

    fn with_url_context(mut self, task: &FirmwareUpgradeTask) -> Self {
        self.stdout = firmware_task_text_context(&self.stdout, task);
        self.stderr = firmware_task_text_context(&self.stderr, task);
        self.error = firmware_task_text_context(&self.error, task);
        self
    }
}

/// Return the saved status on redelivery. Only a fresh task can claim the host,
/// verify its inputs and execute a supervised firmware script. A receipt error
/// leaves the task pending when Scout cannot establish a replayable outcome.
pub(super) async fn run_or_replay_script(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
    config: &SupervisorConfig,
    instrumentation: &Instrumentation,
    poll: ScriptPoll,
) -> crate::CarbideClientResult<FirmwareUpgradeResult> {
    let mut receipt =
        receipt::ScriptReceipt::new(poll, task).map_err(|e| redact_receipt_error(e, task))?;
    if let Some(result) = receipt
        .completed()
        .map_err(|e| redact_receipt_error(e, task))?
    {
        if result.success && !result.error.is_empty() {
            tracing::warn!(upgrade_task_id = %task.upgrade_task_id, cleanup = %result.error,
                "reporting a completed firmware script with a cleanup warning");
        } else {
            tracing::info!(upgrade_task_id = %task.upgrade_task_id, "reporting saved firmware script result");
        }
        return Ok(result);
    }
    let mut attempt = match ScriptAttempt::acquire(config, task, instrumentation.clone()) {
        Ok(attempt) => attempt,
        // Acquisition can fail while another owner awaits its report. Save
        // this rejection independently of the receipt for that earlier attempt.
        Err(error) => {
            let result = FirmwareUpgradeResult::failure(error)
                .with_url_context(task)
                .bounded();
            receipt.save_rejection(&result).await?;
            return Ok(result);
        }
    };
    // Until all downloads pass verification the script cannot have executed.
    // Record that boundary before staging. If the later failure report cannot
    // be saved, a restarted Scout can still report a known non-dispatch.
    let preparing = FirmwareUpgradeResult::failure(
        "Scout stopped before firmware script dispatch; inspect the firmware state for any unfinished staging cleanup",
    );
    if let Err(error) = receipt.save_attempt(Some(&preparing)).await {
        attempt.finish_undispatched(&receipt);
        return Err(error.into());
    }
    let execution =
        match run_firmware_upgrade(client, task, config, &mut attempt, &mut receipt).await {
            // The late writer could still publish the dispatch marker. Preserve the
            // claim and inputs for the next Scout that reads its unknown outcome.
            Err(error) if receipt.write_timed_out() => {
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, error).into());
            }
            result => result,
        };
    let not_started = execution.is_err();
    let clean_if_unsaved = not_started && !receipt.dispatch_record_replaced();
    let result = execution
        .unwrap_or_else(FirmwareUpgradeResult::failure)
        .with_url_context(task);
    let bounded = result.bounded();
    let safe_to_clean = not_started || bounded.success;
    let checkpoint = if safe_to_clean {
        attempt.pending_cleanup_result(&bounded, config, task)
    } else {
        bounded.clone()
    };
    if !result.stdout.is_empty() {
        tracing::info!(stdout = %result.stdout, "[firmware_upgrade] script stdout");
    }
    if !result.stderr.is_empty() {
        tracing::warn!(stderr = %result.stderr, "[firmware_upgrade] script stderr");
    }
    let mut saved = receipt.save_attempt(Some(&checkpoint)).await;
    if let Err(error) = &saved {
        tracing::warn!(%error,
            upgrade_task_id = %task.upgrade_task_id, success = result.success,
            exit_code = result.exit_code, cause = %bounded.error, "firmware script result checkpoint failed");
        // Retry only after a completed write. A late writer still owns the lock.
        if !receipt.write_timed_out() {
            saved = receipt.save_attempt(Some(&checkpoint)).await;
        }
    }
    if let Err(error) = saved {
        // Before the dispatch checkpoint, the saved receipt can still prove
        // non-dispatch. After it, retain the evidence a restarted Scout will need.
        if clean_if_unsaved {
            attempt.finish_undispatched(&receipt);
        }
        return Err(error.into());
    }
    if !safe_to_clean {
        return Ok(checkpoint);
    }
    let cleanup = attempt.finish();
    let final_result = if cleanup.is_empty() {
        bounded
    } else {
        bounded.with_cleanup_diagnostic(&firmware_task_text_context(&cleanup, task))
    };
    Ok(receipt
        .save_cleanup_result(final_result, checkpoint)
        .await?)
}

/// Hold host hardware exclusion and staged inputs through one script execution.
/// A dropped future cannot establish whether dispatch or partial mutation occurred.
struct ScriptAttempt {
    staging: FirmwareStaging,
    claim: Option<DirectMlxClaim>,
    logged_inputs: String,
}

impl ScriptAttempt {
    /// Reserve the host marker before any script or artifact download.
    fn acquire(
        config: &SupervisorConfig,
        task: &FirmwareUpgradeTask,
        instrumentation: Instrumentation,
    ) -> Result<Self, Box<dyn std::error::Error + Send + Sync>> {
        let mut staging = FirmwareStaging::new(instrumentation)?;
        let inputs = staging
            .work_dir()
            .to_str()
            .ok_or("firmware staging path must be valid UTF-8")?;
        let logged_inputs = if firmware_task_text_context(inputs, task) == inputs {
            inputs.to_owned()
        } else {
            "the path recorded in the hardware claim".to_owned()
        };
        let context = format!("scout-script task={} inputs={inputs}", task.upgrade_task_id);
        // Claim before downloading: a Core retry has a new task ID, but must
        // neither mutate again nor accumulate more retained firmware copies.
        let claim = DirectMlxClaim::acquire(config, &context).map_err(
            |error| -> Box<dyn std::error::Error + Send + Sync> {
                if error.kind() == std::io::ErrorKind::AlreadyExists {
                    return format!(
                        "cannot acquire firmware hardware claim in {}: {error}; existing work must finish or be reconciled before another script can run",
                        claim_location(&config.state_directory, task),
                    ).into();
                }
                tracing::warn!(
                    error = %firmware_task_text_context(&error.to_string(), task),
                    state_directory = %firmware_task_text_context(&config.state_directory.to_string_lossy(), task),
                    "could not acquire firmware hardware claim",
                );
                error.into()
            },
        )?;
        staging.retain_on_drop();
        Ok(Self {
            staging,
            claim: Some(claim),
            logged_inputs,
        })
    }

    /// Prepare the warning saved with the outcome until both cleanups have been attempted.
    fn pending_cleanup_result(
        &self,
        result: &FirmwareUpgradeResult,
        config: &SupervisorConfig,
        task: &FirmwareUpgradeTask,
    ) -> FirmwareUpgradeResult {
        let claim = claim_location(&config.state_directory, task);
        let inputs = self.staging.work_dir().to_string_lossy();
        let diagnostic = if firmware_task_text_context(&inputs, task) == inputs {
            format!(
                "cleanup unconfirmed; inspect the hardware claim in {claim} and staged inputs at {inputs}"
            )
        } else {
            format!(
                "cleanup unconfirmed; inspect the hardware claim in {claim} for the staged inputs"
            )
        };
        result.with_cleanup_diagnostic(&diagnostic)
    }

    /// A late preparing or pre-dispatch failure record cannot run the command.
    /// Its storage may still be slow, so keep cleanup off the service thread.
    fn finish_undispatched(self, receipt: &receipt::ScriptReceipt<'_>) {
        if receipt.write_timed_out() {
            tokio::task::spawn_blocking(move || self.finish());
        } else {
            self.finish();
        }
    }

    /// After proven non-dispatch or success, attempt both cleanups independently.
    /// Filesystem failure must not turn a completed mutation into another attempt.
    fn finish(mut self) -> String {
        let mut errors = Vec::new();
        if let Err(error) = std::fs::remove_dir_all(self.staging.work_dir()) {
            errors.push(format!(
                "could not remove staged inputs at {}: {error}",
                self.logged_inputs,
            ));
        }
        if let Err(error) = self.claim.take().expect("attempt owns its claim").release() {
            // A directory-sync error may follow a successful unlink. Do not
            // claim that the marker remains merely because release returned Err.
            errors.push(format!(
                "could not release firmware hardware claim: {error}"
            ));
        }
        let diagnostic = errors.join("; ");
        if !diagnostic.is_empty() {
            tracing::warn!(
                staged_inputs = %self.logged_inputs,
                cleanup = %diagnostic,
                "firmware script cleanup requires operator attention; no script replay is authorized by this diagnostic",
            );
        }
        diagnostic
    }
}

impl Drop for ScriptAttempt {
    fn drop(&mut self) {
        if self.claim.is_some() {
            tracing::warn!(
                staged_inputs = %self.logged_inputs,
                "firmware script inputs and hardware claim retained pending operator reconciliation; process termination does not establish that device-internal work stopped",
            );
        }
    }
}

/// Verify the script and ordered artifacts while constructing their command.
async fn stage_script(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
    staging: &mut FirmwareStaging,
) -> Result<CommandSpec, Box<dyn std::error::Error + Send + Sync>> {
    let script = task
        .script
        .as_ref()
        .ok_or("firmware upgrade task missing script")?;
    let script_path = staging
        .stage(
            client,
            &script.url,
            &script.sha256,
            FirmwareDownloadKind::Script,
            SCRIPT_DOWNLOAD_TIMEOUT,
        )
        .await?;
    let mut command = CommandSpec::new("sh").arg(
        script_path
            .to_str()
            .ok_or("firmware script path must be valid UTF-8")?,
    );
    let download_timeout = Duration::from_secs(task.artifact_download_timeout_seconds.into());
    for artifact in &task.file_artifacts {
        let destination = staging
            .stage(
                client,
                &artifact.url,
                &artifact.sha256,
                FirmwareDownloadKind::Artifact,
                download_timeout,
            )
            .await?;
        command = command.arg(
            destination
                .to_str()
                .ok_or("firmware artifact path must be valid UTF-8")?,
        );
    }
    Ok(command)
}

/// Return Err only for staging or definite non-dispatch. A started tool returns
/// a status even when its effect is uncertain, so the caller retains exclusion.
async fn run_firmware_upgrade(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
    config: &SupervisorConfig,
    attempt: &mut ScriptAttempt,
    receipt: &mut receipt::ScriptReceipt<'_>,
) -> Result<FirmwareUpgradeResult, Box<dyn std::error::Error + Send + Sync>> {
    tracing::info!(
        component_type = %task.component_type,
        target_version = %task.target_version,
        "[firmware_upgrade] starting",
    );
    let command = stage_script(client, task, &mut attempt.staging).await?;
    let executor = match &config.supervisor_path {
        Some(path) => FirmwareToolExecutor::with_supervisor_path(path),
        None => FirmwareToolExecutor::default(),
    }
    .with_working_directory(attempt.staging.work_dir())
    .with_environment([
        (
            OsString::from("DOWNLOAD_DIR"),
            attempt.staging.download_dir().as_os_str().to_owned(),
        ),
        (
            OsString::from("COMPONENT_TYPE"),
            OsString::from(&task.component_type),
        ),
        (
            OsString::from("TARGET_VERSION"),
            OsString::from(&task.target_version),
        ),
    ]);
    let timeout = Duration::from_secs(task.execution_timeout_seconds.into());
    // Commit uncertainty before the first external command can start.
    receipt.save_attempt(None).await?;
    tracing::info!(
        staged_inputs = %attempt.logged_inputs,
        "[firmware_upgrade] files downloaded; executing supervised script",
    );
    let result = executor.execute(&command, timeout).await;
    let result = match result {
        Ok(output) => {
            let success = output.status.success();
            let error = if success {
                String::new()
            } else {
                // A completed opaque script can fail after partial mutation.
                format!(
                    "script exited unsuccessfully; inputs retained at {}; hardware access remains blocked pending operator reconciliation",
                    attempt.staging.work_dir().display(),
                )
            };
            FirmwareUpgradeResult {
                success,
                exit_code: output.status.code().unwrap_or(-1),
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
                error,
            }
        }
        Err(
            error @ (AttemptError::NotStarted { .. } | AttemptError::SupervisorNotStarted { .. }),
        ) => {
            return Err(error.into());
        }
        Err(AttemptError::Started {
            status,
            stdout,
            stderr,
            reason,
            cleanup_errors,
            ..
        }) => {
            let reason = match reason {
                AttemptFailure::Deadline(_) => format!(
                    "script timed out after {} seconds",
                    task.execution_timeout_seconds
                ),
                reason => reason.to_string(),
            };
            let mut cleanup = String::new();
            for (index, error) in cleanup_errors.iter().enumerate() {
                if index > 0 {
                    cleanup.push_str("; ");
                }
                write!(cleanup, "{error}").expect("writing to a String cannot fail");
            }
            let error = format!(
                "{reason}; cleanup: {cleanup}; inputs retained at {}; hardware access remains blocked pending operator reconciliation; process termination does not establish that device-internal work stopped",
                attempt.staging.work_dir().display(),
            );
            FirmwareUpgradeResult {
                success: false,
                exit_code: status.and_then(|status| status.code()).unwrap_or(-1),
                stdout: String::from_utf8_lossy(&stdout).into_owned(),
                stderr: String::from_utf8_lossy(&stderr).into_owned(),
                error,
            }
        }
    };
    Ok(result)
}

/// Give each script test a private claim root and the matching compiled helper.
#[cfg(test)]
struct FirmwareUpgradeFixture {
    root: tempfile::TempDir,
    config: SupervisorConfig,
}

#[cfg(test)]
impl FirmwareUpgradeFixture {
    /// Use `LIBMLX_TEST_STATE_DIRECTORY` when scratch ancestors are shared.
    fn new() -> Self {
        use std::os::unix::fs::PermissionsExt;
        use std::path::Path;

        let root = match std::env::var_os("LIBMLX_TEST_STATE_DIRECTORY") {
            Some(parent) => tempfile::tempdir_in(parent),
            None => tempfile::tempdir(),
        }
        .expect("create private script firmware fixture");
        std::fs::set_permissions(root.path(), std::fs::Permissions::from_mode(0o700))
            .expect("protect script fixture root");
        let executable = std::env::current_exe().expect("locate Scout test executable");
        let helper = executable
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::parent)
            .expect("test executable has no fifth-level parent directory")
            .join("mlx-firmware-supervisor");
        assert!(
            helper.is_file(),
            "run cargo make build-nic-firmware-test-helper before Scout unit tests"
        );
        let config = SupervisorConfig {
            state_directory: root.path().join("firmware"),
            supervisor_path: Some(helper),
            ..SupervisorConfig::default()
        };
        Self { root, config }
    }

    /// Read the original attempt path from its durable diagnostic marker.
    fn retained_inputs(&self) -> Option<std::path::PathBuf> {
        let bytes = std::fs::read(self.config.state_directory.join("mutation.json")).ok()?;
        let marker: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
        let (_, path) = marker["device_identity"].as_str()?.split_once(" inputs=")?;
        Some(path.into())
    }
}

#[cfg(test)]
impl Drop for FirmwareUpgradeFixture {
    fn drop(&mut self) {
        if let Some(path) = self.retained_inputs()
            && path.exists()
            && let Err(error) = std::fs::remove_dir_all(&path)
        {
            eprintln!(
                "could not remove retained fixture inputs at {}: {error}",
                path.display()
            );
        }
    }
}

#[cfg(test)]
async fn firmware_script_result(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
    config: &SupervisorConfig,
    instrumentation: &Instrumentation,
) -> crate::CarbideClientResult<FirmwareUpgradeResult> {
    run_or_replay_script(
        client,
        task,
        config,
        instrumentation,
        ScriptPoll::begin(config).map_err(|error| redact_receipt_error(error, task))?,
    )
    .await
}

#[cfg(test)]
async fn handle_firmware_upgrade(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
    config: &SupervisorConfig,
    instrumentation: &Instrumentation,
) -> FirmwareUpgradeResult {
    firmware_script_result(client, task, config, instrumentation)
        .await
        .expect("read and persist private firmware script receipt")
}

/// Run a staging test with isolated supervisor ownership.
#[cfg(test)]
pub(super) async fn handle_firmware_upgrade_for_test(
    client: &reqwest::Client,
    task: &FirmwareUpgradeTask,
) -> FirmwareUpgradeResult {
    let fixture = FirmwareUpgradeFixture::new();
    handle_firmware_upgrade(
        client,
        task,
        &fixture.config,
        &carbide_instrument::Instrumentation::noop(),
    )
    .await
}

#[cfg(test)]
mod tests {
    use axum::Router;
    use axum::routing::get;
    use carbide_instrument::testing::{capture_logs, capture_logs_async};
    use rpc::scout_firmware_upgrade::FileArtifact;
    use sha2::{Digest, Sha256};
    use tokio::net::TcpListener;

    use super::*;

    // start_file_server spins up a lightweight HTTP server that serves
    // static content at the given routes. Returns the base URL.
    async fn start_file_server(routes: Vec<(&'static str, &'static str)>) -> String {
        let mut app = Router::new();
        for (path, body) in routes {
            app = app.route(path, get(move || async move { body }));
        }

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });

        format!("http://{addr}")
    }

    fn sha256_hex(data: &str) -> String {
        hex::encode(Sha256::digest(data.as_bytes()))
    }

    fn script_artifact(base: &str, path: &str, content: &str) -> FileArtifact {
        FileArtifact {
            url: format!("{base}{path}"),
            sha256: sha256_hex(content),
        }
    }

    #[tokio::test]
    async fn redelivery_reuses_bounded_completion() {
        let fixture = FirmwareUpgradeFixture::new();
        let instrumentation = Instrumentation::global();
        let directory = tempfile::tempdir().unwrap();
        let marker = directory.path().join("executions");
        let script = format!(
            "#!/bin/sh\nprintf run >> \"$COMPONENT_TYPE\"\necho complete\nprintf '{}'",
            "x".repeat(3000)
        );
        let body = script.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            axum::serve(
                listener,
                Router::new().route(
                    "/upgrade.sh",
                    get(move || {
                        let body = body.clone();
                        async move { body }
                    }),
                ),
            )
            .await
            .unwrap();
        });
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "receipt-task".into(),
            component_type: marker.to_str().unwrap().into(),
            script: Some(script_artifact(&base, "/upgrade.sh", &script)),
            execution_timeout_seconds: 5,
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let result = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(
            result.stdout.len(),
            crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE
        );
        let original = result.clone();
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "run");
        // Simulate loss of the completion report: Core delivers the same task again.
        let result = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap();
        assert!(result.success);
        assert_eq!(result, original);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "run");

        let mut changed = task.clone();
        changed.target_version = "different".into();
        let conflict = firmware_script_result(&client, &changed, &fixture.config, &instrumentation)
            .await
            .unwrap_err();
        assert!(
            conflict
                .to_string()
                .contains("reused with different contents"),
            "{conflict}"
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "run");

        changed.upgrade_task_id = "next-task".into();
        assert!(
            firmware_script_result(&client, &changed, &fixture.config, &instrumentation)
                .await
                .unwrap()
                .success
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "runrun");

        // An existing empty receipt is damaged state. Only an absent file means a first run.
        let receipt = fixture
            .config
            .state_directory
            .join("scout-script-result.json");
        let empty = br#"{"attempt":null,"rejected":null}"#;
        std::fs::write(&receipt, empty).unwrap();
        let error = firmware_script_result(&client, &changed, &fixture.config, &instrumentation)
            .await
            .unwrap_err();
        assert!(
            error
                .to_string()
                .contains("no firmware script result in existing receipt"),
            "{error}"
        );
        assert_eq!(std::fs::read(receipt).unwrap(), empty);
        assert_eq!(std::fs::read_to_string(&marker).unwrap(), "runrun");
    }

    fn test_runtime() -> tokio::runtime::Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("test runtime should build")
    }

    #[test]
    fn firmware_upgrade_redacts_only_task_urls_from_status_context() {
        const TASK_SECRET: &str = "TASK_URL_SECRET_MARKER";
        const UNRELATED_SECRET: &str = "UNRELATED_URL_SECRET_MARKER";
        const ARTIFACT: &str = "firmware";

        let runtime = test_runtime();
        let mut output = None;
        let logs = capture_logs(|| {
            output = Some(runtime.block_on(async {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let addr = listener.local_addr().unwrap();
                let script_url =
                    format!("HTTP:/{addr}/scripts/upgrade.sh?token={TASK_SECRET}#{TASK_SECRET}");
                let canonical_script_url = reqwest::Url::parse(&script_url).unwrap().to_string();
                let unrelated_url = format!(
                    "https://user:password@other.example/output.bin?token={UNRELATED_SECRET}"
                );
                let script = format!(
                    "#!/bin/sh\n\
                     echo \"raw={script_url}\"\n\
                     echo \"canonical={canonical_script_url}\"\n\
                     echo \"failed={script_url} unrelated={unrelated_url}\" >&2\n"
                );
                let script_body = script.clone();
                let app = Router::new()
                    .route(
                        "/scripts/upgrade.sh",
                        get(move || {
                            let body = script_body.clone();
                            async move { body }
                        }),
                    )
                    .route("/firmware/blob.bin", get(|| async { ARTIFACT }));
                tokio::spawn(async move {
                    axum::serve(listener, app).await.unwrap();
                });
                let task = FirmwareUpgradeTask {
                    upgrade_task_id: "test-upgrade-task-id".into(),
                    component_type: "cpld".into(),
                    target_version: "1.2.3".into(),
                    script: Some(FileArtifact {
                        // Match the raw, trimmed spelling printed by the script as well as
                        // the canonical URL the transport uses.
                        url: format!(" {script_url} "),
                        sha256: sha256_hex(&script),
                    }),
                    execution_timeout_seconds: 30,
                    artifact_download_timeout_seconds: 30,
                    file_artifacts: vec![FileArtifact {
                        url: format!(
                            "http://{addr}/firmware/blob.bin?token={TASK_SECRET}#{TASK_SECRET}"
                        ),
                        sha256: sha256_hex(ARTIFACT),
                    }],
                };

                let fixture = FirmwareUpgradeFixture::new();
                let result = handle_firmware_upgrade(
                    &reqwest::Client::new(),
                    &task,
                    &fixture.config,
                    &Instrumentation::noop(),
                )
                .await;
                let saved = std::fs::read_to_string(
                    fixture
                        .config
                        .state_directory
                        .join("scout-script-result.json"),
                )
                .unwrap();
                assert!(!saved.contains(TASK_SECRET));
                assert!(saved.contains(UNRELATED_SECRET));
                let loggable_script_url =
                    LoggableFirmwareUrl::new(&script_url).as_str().to_string();
                (result, loggable_script_url, unrelated_url)
            }));
        });
        let (result, loggable_script_url, unrelated_url) =
            output.expect("upgrade should produce a result");

        assert!(result.success, "upgrade failed: {}", result.error);
        assert_eq!(result.stdout.matches(&loggable_script_url).count(), 2);
        assert!(result.stderr.contains(&format!(
            "failed={loggable_script_url} unrelated={unrelated_url}"
        )));
        let observed = format!("{result:?}\n{logs:?}");
        assert!(!observed.contains(TASK_SECRET));
        assert!(observed.contains(UNRELATED_SECRET));
    }

    #[test]
    fn overlapping_task_urls_do_not_recreate_a_signed_url() {
        let url = "https://example.org/upgrade";
        let task = FirmwareUpgradeTask {
            script: Some(FileArtifact {
                url: format!("{url}?token=SECRET"),
                ..Default::default()
            }),
            file_artifacts: vec![FileArtifact {
                url: format!("{url}#fragment"),
                ..Default::default()
            }],
            ..Default::default()
        };
        let diagnostic = format!("download {url}#fragment?token=SECRET from cache");
        // A protocol delimiter on its own identifies no particular task URL.
        for scheme_only in [
            "last protocol queried was https:",
            "invalid delimiter https:/",
            "missing host https://",
        ] {
            assert_eq!(firmware_task_text_context(scheme_only, &task), scheme_only);
        }
        let safe = firmware_task_text_context(&diagnostic, &task);
        assert_eq!(safe, "download <redacted firmware URL> from cache");
        assert_eq!(firmware_task_text_context(&safe, &task), safe);
        // A canonicalized fragment can also expose a truncated signed query.
        assert!(
            !firmware_task_text_context(&format!("{url}#fragment?token=SECR"), &task)
                .contains("SECR")
        );
        // Leading whitespace in the raw artifact URL must not outrank the script's longer signature.
        let mut spaced = task.clone();
        let padding = " ".repeat(32);
        spaced.script.as_mut().unwrap().url = format!("{url}?sig=foo&secret=SYNTHETIC");
        spaced.file_artifacts[0].url = format!("{padding}{url}?sig=foo");
        assert_eq!(
            firmware_task_text_context(
                &format!("before {padding}{url}?sig=foo&secret=SYNTHETIC, after"),
                &spaced
            ),
            format!("before {padding}{url}, after")
        );
        let mut redirect = task.clone();
        redirect.script.as_mut().unwrap().url = format!("{url}?next=https://target.test/p?sig=AB");
        redirect.file_artifacts[0].url = "https://target.test/p?sig=ABCDEFG".into();
        assert_eq!(
            firmware_task_text_context(
                &format!("{url}?next=https://target.test/p?sig=ABCDEFG"),
                &redirect
            ),
            "<redacted firmware URL>"
        );
        for (left, right) in [("key", "key-long-secret"), ("key-long-secret", "key")] {
            let mut overlap = task.clone();
            overlap.script.as_mut().unwrap().url = format!("{url}?token={left}");
            overlap.file_artifacts[0].url = format!("{url}?token={right}");
            overlap.file_artifacts.push(FileArtifact {
                url: format!("{url}#f"),
                ..Default::default()
            });
            for ending in ["key-long-secret", "key-long-sec"] {
                let combined = format!("{url}#f?token={ending}");
                assert_eq!(
                    firmware_task_text_context(&combined, &overlap),
                    "<redacted firmware URL>"
                );
            }
            for suffix in ["key-long-secret", "key-long-sec"] {
                assert_eq!(
                    firmware_task_text_context(&format!("{url}?token={suffix}"), &overlap),
                    url
                );
            }
        }
    }

    /// Real supervisor truncation must not expose a known URL's trailing secret.
    #[tokio::test]
    async fn capped_script_output_redacts_a_truncated_task_url() {
        const SECRET: &str = "CAP_TASK_SECRET";
        const UNRELATED: &str = "http://other.example/log?token=KEEP_UNRELATED_SECRET";
        const OUTPUT_LIMIT: usize = 1024 * 1024;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!(
            "http://{}/scripts/overflow.sh?token={SECRET}&tail=remaining-query-padding",
            listener.local_addr().unwrap(),
        );
        let cutoff = url.find("&tail=").unwrap() + "&tail=remaining".len();
        let prefix = format!("{UNRELATED}\n{url}\n");
        let filler = OUTPUT_LIMIT - prefix.len() - cutoff;
        let script = format!(
            "#!/bin/sh\nprintf '%s' '{prefix}'\nhead -c {filler} /dev/zero | tr '\\000' x\nprintf '%s' '{url}'\n",
        );
        let body = script.clone();
        let app = Router::new().route(
            "/scripts/overflow.sh",
            get(move || {
                let body = body.clone();
                async move { body }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "capped-output-script".into(),
            script: Some(FileArtifact {
                url: url.clone(),
                sha256: sha256_hex(&script),
            }),
            execution_timeout_seconds: 30,
            ..FirmwareUpgradeTask::default()
        };
        let fixture = FirmwareUpgradeFixture::new();
        let (result, logs) = capture_logs_async(handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        assert!(!result.success);
        assert!(
            result.error.contains("output exceeded 1 MiB"),
            "{}",
            result.error
        );
        assert!(logs.iter().any(|log| {
            log.field("stdout")
                .is_some_and(|stdout| stdout.ends_with(LoggableFirmwareUrl::new(&url).as_str()))
        }));
        let inputs = fixture
            .retained_inputs()
            .expect("overflow retains hardware exclusion");
        assert_eq!(
            std::fs::read_to_string(inputs.join("overflow.sh")).unwrap(),
            script
        );
        let persisted = std::fs::read_to_string(
            fixture
                .config
                .state_directory
                .join("scout-script-result.json"),
        )
        .unwrap();
        assert!(!persisted.contains(SECRET));
        let record: serde_json::Value = serde_json::from_str(&persisted).unwrap();
        assert_eq!(
            record["attempt"]["result"]["stdout"].as_str(),
            Some(result.stdout.as_str())
        );
        assert_eq!(
            result.stdout.len(),
            crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE
        );
        assert!(
            result
                .stdout
                .contains(LoggableFirmwareUrl::new(&url).as_str())
        );
        let replay = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &Instrumentation::noop(),
        )
        .await;
        assert_eq!(replay, result);
        assert!(result.stdout.contains(UNRELATED));
        let observed = format!("{result:?} {logs:?}");
        assert!(!observed.contains(SECRET));
        assert!(logs.iter().any(|log| {
            log.field("stdout")
                .is_some_and(|stdout| stdout.contains(UNRELATED))
        }));
    }

    /// Filesystem faults after a settled attempt must not skip the other cleanup.
    #[test]
    fn settled_script_cleanup_attempts_staging_and_claim_release_independently() {
        enum Fault {
            Staging,
            Claim,
        }
        for (scenario, fault) in [
            ("staging removal", Fault::Staging),
            ("claim unlink", Fault::Claim),
        ] {
            let fixture = FirmwareUpgradeFixture::new();
            let task = FirmwareUpgradeTask {
                upgrade_task_id: "cleanup-fault".into(),
                ..FirmwareUpgradeTask::default()
            };
            let attempt = ScriptAttempt::acquire(
                &fixture.config,
                &task,
                carbide_instrument::Instrumentation::noop(),
            )
            .unwrap();
            let inputs = attempt.staging.work_dir().to_path_buf();
            let marker = fixture.config.state_directory.join("mutation.json");
            match fault {
                Fault::Staging => {
                    std::fs::remove_dir_all(&inputs).unwrap();
                    std::fs::write(&inputs, b"retained cleanup evidence").unwrap();
                }
                Fault::Claim => {
                    std::fs::remove_file(&marker).unwrap();
                    std::fs::create_dir(&marker).unwrap();
                }
            }
            let diagnostic = attempt.finish();
            match fault {
                Fault::Staging => {
                    let evidence = std::fs::read(&inputs).unwrap();
                    std::fs::remove_file(&inputs).unwrap();
                    assert_eq!(evidence, b"retained cleanup evidence");
                    assert!(
                        !marker.exists(),
                        "{scenario}: exclusion released despite staging fault"
                    );
                    assert!(
                        diagnostic.contains(&inputs.display().to_string()),
                        "{diagnostic}"
                    );
                }
                Fault::Claim => {
                    assert!(
                        !inputs.exists(),
                        "{scenario}: inputs removed despite claim fault"
                    );
                    assert!(marker.is_dir());
                    assert!(
                        diagnostic.contains("could not release firmware hardware claim"),
                        "{diagnostic}"
                    );
                }
            }
        }
    }

    /// A completed mutation remains successful when only local evidence cleanup fails.
    #[tokio::test]
    async fn successful_script_with_cleanup_failure_still_reports_success() {
        let script = r#"#!/bin/sh
set -eu
work="$PWD"
cd /
rm -rf "$work"
printf 'cleanup evidence' > "$work"
printf '%s\n' "$work"
printf 'mutation completed'
"#;
        let (task, _) = counted_script_task(script).await;
        let fixture = FirmwareUpgradeFixture::new();
        let (result, logs) = capture_logs_async(handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        let inputs = std::path::PathBuf::from(result.stdout.lines().next().unwrap());
        let evidence = std::fs::read(&inputs).unwrap();
        std::fs::remove_file(&inputs).unwrap();
        assert_eq!(evidence, b"cleanup evidence");
        assert!(result.success, "{}", result.error);
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("mutation completed"));
        assert!(result.error.contains(&format!(
            "could not remove staged inputs at {}",
            inputs.display()
        )));
        assert_eq!(
            handle_firmware_upgrade(
                &reqwest::Client::new(),
                &task,
                &fixture.config,
                &Instrumentation::noop()
            )
            .await,
            result
        );
        assert!(
            !fixture
                .config
                .state_directory
                .join("mutation.json")
                .exists()
        );
        assert!(
            logs.iter()
                .any(|log| log.message.contains("cleanup requires operator attention"))
        );
        assert!(
            logs.iter()
                .all(|log| !log.message.contains("completion is uncertain"))
        );
    }

    #[tokio::test]
    async fn test_successful_upgrade() {
        let script = r#"#!/bin/sh
set -eu
test "$(cat "$1")" = "binary-data"
printf '%s\n' "$PWD"
echo "upgrade complete"
"#;
        let firmware_content = "binary-data";
        let base = start_file_server(vec![
            ("/scripts/upgrade.sh", script),
            ("/firmware/blob.bin", firmware_content),
        ])
        .await;

        let task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpld".into(),
            target_version: "1.2.3".into(),
            script: Some(script_artifact(&base, "/scripts/upgrade.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![FileArtifact {
                url: format!("{base}/firmware/blob.bin"),
                sha256: sha256_hex(firmware_content),
            }],
        };

        let fixture = FirmwareUpgradeFixture::new();
        let result = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;

        assert!(
            result.success,
            "expected success, got error: {}",
            result.error
        );
        assert_eq!(result.exit_code, 0);
        assert!(result.stdout.contains("upgrade complete"));
        assert!(result.error.is_empty());
        let work_dir = std::path::Path::new(result.stdout.lines().next().unwrap());
        assert!(!work_dir.exists(), "successful inputs were removed");
        assert!(
            !fixture
                .config
                .state_directory
                .join("mutation.json")
                .exists(),
            "successful claim was released"
        );
    }

    /// Count script downloads so blocked replacement tasks cannot stage another copy.
    async fn counted_script_task(
        script: &'static str,
    ) -> (
        FirmwareUpgradeTask,
        std::sync::Arc<std::sync::atomic::AtomicUsize>,
    ) {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let downloads = Arc::new(AtomicUsize::new(0));
        let requests = downloads.clone();
        let app = Router::new()
            .route(
                "/scripts/upgrade.sh",
                get(move || {
                    requests.fetch_add(1, Ordering::SeqCst);
                    async move { script }
                }),
            )
            .route("/firmware/blob.bin", get(|| async { "checked-firmware" }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "first-script-attempt".into(),
            component_type: "cx7".into(),
            target_version: "1.0.0".into(),
            script: Some(script_artifact(&base, "/scripts/upgrade.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![script_artifact(
                &base,
                "/firmware/blob.bin",
                "checked-firmware",
            )],
        };
        (task, downloads)
    }

    /// A new Core UUID must preserve the original marker and avoid another download.
    async fn assert_retry_blocked(
        fixture: &FirmwareUpgradeFixture,
        task: &FirmwareUpgradeTask,
        downloads: &std::sync::atomic::AtomicUsize,
    ) {
        use std::sync::atomic::Ordering;

        let before = std::fs::read(fixture.config.state_directory.join("mutation.json")).unwrap();
        let claim: serde_json::Value = serde_json::from_slice(&before).unwrap();
        assert_eq!(
            claim["device_identity"],
            format!(
                "scout-script task={} inputs={}",
                task.upgrade_task_id,
                fixture.retained_inputs().unwrap().display()
            )
        );
        let mut retry = task.clone();
        retry.upgrade_task_id = "fresh-core-task-id".into();
        let result = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &retry,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;
        assert!(!result.success);
        assert!(
            result.error.contains("existing work must finish"),
            "{}",
            result.error
        );
        assert_eq!(
            downloads.load(Ordering::SeqCst),
            1,
            "blocked retry did not download again"
        );
        assert_eq!(
            std::fs::read(fixture.config.state_directory.join("mutation.json")).unwrap(),
            before,
            "blocked retry did not replace the original claim",
        );
    }

    /// Reopening between the terminal save and cleanup must expose the unfinished cleanup.
    #[tokio::test]
    async fn restart_before_cleanup_reports_success_and_retained_claim() {
        use std::os::unix::fs::DirBuilderExt;

        let (mut task, downloads) =
            counted_script_task("printf mutated > \"$DOWNLOAD_DIR/mutation\"").await;
        let mut fixture = FirmwareUpgradeFixture::new();
        // A legal site path can contain the raw, noncanonical spelling of a signed task URL.
        let artifact = &mut task.file_artifacts[0];
        let public_url = artifact.url.clone();
        artifact.url = format!(
            "{}?token=cleanup-secret",
            public_url.replacen("http://", "http:", 1)
        );
        fixture.config.state_directory = fixture.root.path().join(&artifact.url);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(fixture.config.state_directory.parent().unwrap())
            .unwrap();
        let client = reqwest::Client::new();
        let config = &fixture.config;
        let mut receipt =
            receipt::ScriptReceipt::new(ScriptPoll::begin(config).unwrap(), &task).unwrap();
        let mut attempt = ScriptAttempt::acquire(config, &task, Instrumentation::noop()).unwrap();
        let result = run_firmware_upgrade(&client, &task, config, &mut attempt, &mut receipt)
            .await
            .unwrap();
        assert!(result.success);
        let checkpoint = attempt.pending_cleanup_result(&result, config, &task);
        receipt.save_attempt(Some(&checkpoint)).await.unwrap();
        let inputs = attempt.staging.work_dir().to_owned();
        drop(receipt);
        drop(attempt);
        let replay = firmware_script_result(&client, &task, config, &Instrumentation::noop())
            .await
            .unwrap();
        assert!(replay.success && replay.error.contains("cleanup unconfirmed"));
        // Very long staging paths may be truncated after the claim location.
        let (claim, staged) = replay.error.split_once(" and staged inputs at ").unwrap();
        assert!(claim.contains("MLX_FIRMWARE_STATE_DIRECTORY"));
        assert!(
            claim.contains(
                SupervisorConfig::default()
                    .state_directory
                    .to_str()
                    .unwrap()
            )
        );
        assert!(!claim.contains(&public_url));
        let prefix_bytes = replay.error.len() - staged.len();
        let available = crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE - prefix_bytes;
        assert_eq!(staged, crate::truncate(inputs.to_str().unwrap(), available));
        assert!(!replay.error.contains("cleanup-secret"));
        assert_eq!(
            std::fs::read(inputs.join("downloads/mutation")).unwrap(),
            b"mutated"
        );
        assert_retry_blocked(&fixture, &task, &downloads).await;
    }

    /// Disk errors during staging must not make a verified non-dispatch look like an unknown burn.
    #[tokio::test]
    async fn failed_staging_checkpoint_keeps_proof_that_script_never_started() {
        let fixture = std::sync::Arc::new(FirmwareUpgradeFixture::new());
        let receipt = fixture
            .config
            .state_directory
            .join("scout-script-result.json");
        let path = receipt.clone();
        let claimed = fixture.clone();
        let (inputs_tx, inputs_rx) = std::sync::mpsc::channel();
        let server = Router::new().route(
            "/script",
            get(move || {
                // Capture the actual staged directory before the checksum rejection.
                inputs_tx.send(claimed.retained_inputs().unwrap()).unwrap();
                std::fs::rename(&path, path.with_extension("saved")).unwrap();
                std::fs::create_dir(&path).unwrap();
                async { "wrong bytes" }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "failed-stage".into(),
            script: Some(script_artifact(
                &base,
                "/script?token=checksum-secret",
                "expected bytes",
            )),
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let instrumentation = Instrumentation::noop();
        let (outcome, logs) = capture_logs_async(firmware_script_result(
            &client,
            &task,
            &fixture.config,
            &instrumentation,
        ))
        .await;
        let error = outcome.unwrap_err();
        assert!(logs.iter().any(|entry| {
            entry
                .field("cause")
                .is_some_and(|cause| cause.contains("checksum mismatch"))
        }));
        assert!(!format!("{logs:?}").contains("checksum-secret"));
        assert!(
            error
                .to_string()
                .contains("persist Scout firmware script results")
        );
        let inputs = inputs_rx
            .try_recv()
            .expect("the download observed the claim");
        assert!(!inputs.exists());
        let marker = fixture.config.state_directory.join("mutation.json");
        assert!(!marker.exists());
        std::fs::remove_dir(&receipt).unwrap();
        std::fs::rename(receipt.with_extension("saved"), &receipt).unwrap();
        let replay = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap();
        assert!(!replay.success && replay.error.contains("before firmware script dispatch"));
        assert!(!marker.exists());
    }

    /// The helper rejects dispatch after Scout has saved an unknown outcome. If
    /// both terminal writes fail, preserve the evidence the restarted Scout sees.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn unstarted_helper_keeps_claim_if_dispatch_record_cannot_be_replaced() {
        use std::os::unix::fs::PermissionsExt;

        let (mut task, downloads) = counted_script_task("touch \"$TARGET_VERSION\"").await;
        let mut fixture = FirmwareUpgradeFixture::new();
        let root = fixture.config.state_directory.clone();
        let mutation = fixture.root.path().join("mutation");
        task.target_version = mutation.to_str().unwrap().into();
        task.component_type = root.to_str().unwrap().into();

        // Exit before the supervisor handshake, after making the receipt unwritable.
        let helper = fixture.root.path().join("reject-before-handshake");
        std::fs::write(
            &helper,
            r#"#!/bin/sh
set -eu
f="$COMPONENT_TYPE/scout-script-result"
mv "$f.json" "$f.saved"
mkdir "$f.json"
"#,
        )
        .unwrap();
        std::fs::set_permissions(&helper, std::fs::Permissions::from_mode(0o700)).unwrap();
        fixture.config.supervisor_path = Some(helper);
        let client = reqwest::Client::new();
        let outcome =
            firmware_script_result(&client, &task, &fixture.config, &Instrumentation::noop()).await;
        assert!(
            outcome
                .unwrap_err()
                .to_string()
                .contains("persist Scout firmware script results")
        );
        assert!(!mutation.exists());
        assert!(
            fixture
                .retained_inputs()
                .unwrap()
                .join("downloads/blob.bin")
                .is_file()
        );

        let receipt = root.join("scout-script-result.json");
        std::fs::remove_dir(&receipt).unwrap();
        std::fs::rename(receipt.with_extension("saved"), receipt).unwrap();
        let replay =
            firmware_script_result(&client, &task, &fixture.config, &Instrumentation::noop()).await;
        assert!(
            replay
                .unwrap_err()
                .to_string()
                .contains("no confirmed outcome")
        );
        assert_retry_blocked(&fixture, &task, &downloads).await;
    }

    /// Losing the receipt write after the script exits must keep the original exclusion.
    #[tokio::test]
    async fn failed_receipt_commit_preserves_claim_and_inputs() {
        use std::os::unix::fs::{DirBuilderExt, symlink};

        let mut fixture = FirmwareUpgradeFixture::new();
        // Move the checkpoint from inside the script so the terminal save fails
        // only after the hardware command has demonstrably started.
        let script = r#"f="$COMPONENT_TYPE/scout-script-result"; printf tool-stdout; printf tool-stderr >&2; printf done >> "$DOWNLOAD_DIR/mutations" && mv "$f.json" "$f.saved" && mkdir "$f.json""#;
        let server = Router::new().route("/script", get(move || async move { script }));
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, server).await.unwrap() });
        // A task URL in a configured path must stay redacted in both warnings and returned errors.
        let url = format!(
            "{}/script?token=checkpoint-secret",
            base.replacen("http://", "http:", 1)
        );
        fixture.config.state_directory = fixture.root.path().join(&url);
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(fixture.config.state_directory.parent().unwrap())
            .unwrap();
        let destination = fixture
            .config
            .state_directory
            .join("scout-script-result.json");
        let script_root = fixture.root.path().join("script-root");
        symlink(&fixture.config.state_directory, &script_root).unwrap();
        let mut task = FirmwareUpgradeTask {
            upgrade_task_id: "uncertain-save".into(),
            component_type: script_root.to_str().unwrap().into(),
            script: Some(FileArtifact {
                url,
                sha256: sha256_hex(script),
            }),
            execution_timeout_seconds: 5,
            ..Default::default()
        };
        let client = reqwest::Client::new();
        let instrumentation = Instrumentation::noop();
        let (outcome, logs) = capture_logs_async(firmware_script_result(
            &client,
            &task,
            &fixture.config,
            &instrumentation,
        ))
        .await;
        let error = outcome.unwrap_err();
        assert!(logs.iter().any(|entry| {
            entry
                .field("stdout")
                .is_some_and(|v| v.contains("tool-stdout"))
        }));
        assert!(logs.iter().any(|entry| {
            entry
                .field("stderr")
                .is_some_and(|v| v.contains("tool-stderr"))
        }));
        assert!(!format!("{error} {logs:?}").contains("checkpoint-secret"));
        assert!(
            error
                .to_string()
                .contains("persist Scout firmware script results"),
            "{error}"
        );
        let inputs = fixture
            .retained_inputs()
            .expect("unconfirmed receipt retains hardware exclusion");
        std::fs::remove_dir(&destination).unwrap();
        std::fs::rename(destination.with_extension("saved"), &destination).unwrap();
        let original = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap_err();
        assert!(
            original.to_string().contains("no confirmed outcome"),
            "{original}"
        );
        let location = format!(
            "MLX_FIRMWARE_STATE_DIRECTORY (default {})",
            SupervisorConfig::default().state_directory.display()
        );
        assert!(original.to_string().contains(&location), "{original}");
        assert!(!original.to_string().contains("/script"), "{original}");
        assert!(
            !original.to_string().contains("checkpoint-secret"),
            "{original}"
        );
        let original_task = task.clone();
        task.upgrade_task_id = "replacement".into();
        let replacement = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap();
        assert!(!replacement.success && replacement.error.contains("existing work must finish"));
        // Recording the replacement's rejection must preserve the original task's uncertainty.
        assert_eq!(
            firmware_script_result(&client, &task, &fixture.config, &instrumentation)
                .await
                .unwrap(),
            replacement
        );
        assert_eq!(
            firmware_script_result(&client, &original_task, &fixture.config, &instrumentation)
                .await
                .unwrap_err()
                .to_string(),
            original.to_string()
        );
        assert_eq!(fixture.retained_inputs().as_deref(), Some(inputs.as_path()));
        assert_eq!(
            std::fs::read(inputs.join("downloads/mutations")).unwrap(),
            b"done"
        );
    }

    /// A canceled script download leaves its partial input with the task that owns the claim.
    #[tokio::test]
    async fn cancel_partial_script_download_blocks_replacement() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::body::{Body, Bytes};
        use futures_util::{StreamExt, stream};

        let downloads = Arc::new(AtomicUsize::new(0));
        let requests = downloads.clone();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/upgrade.sh", listener.local_addr().unwrap());
        let router = Router::new().route(
            "/upgrade.sh",
            get(move || {
                requests.fetch_add(1, Ordering::SeqCst);
                async {
                    Body::from_stream(
                        stream::once(async {
                            Ok::<_, std::io::Error>(Bytes::from_static(b"partial script"))
                        })
                        .chain(stream::pending()),
                    )
                }
            }),
        );
        tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "partial-script".into(),
            script: Some(FileArtifact {
                url,
                sha256: sha256_hex("complete script"),
            }),
            ..Default::default()
        };
        let fixture = FirmwareUpgradeFixture::new();
        let client = reqwest::Client::new();
        let instrumentation = Instrumentation::noop();
        let mut attempt = Box::pin(firmware_script_result(
            &client,
            &task,
            &fixture.config,
            &instrumentation,
        ));
        let inputs = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                tokio::select! {
                    result = &mut attempt => panic!("unfinished body returned {result:?}"),
                    () = tokio::task::yield_now() => {
                        if let Some(inputs) = fixture.retained_inputs()
                            && std::fs::read(inputs.join("upgrade.sh")).is_ok_and(|bytes| bytes == b"partial script") {
                            break inputs;
                        }
                    }
                }
            }
        }).await.expect("script bytes must reach disk before cancellation");
        // A second Scout cannot publish an acquisition error for the still-running task.
        let bytes = std::fs::read(
            fixture
                .config
                .state_directory
                .join("scout-script-result.json"),
        )
        .unwrap();
        let contender_config = fixture.config.clone();
        let contender = tokio::task::spawn_blocking(move || {
            ScriptPoll::begin(&contender_config)
                .err()
                .map(|error| error.kind())
        });
        let contention = tokio::time::timeout(Duration::from_secs(5), contender)
            .await
            .expect("contending Scout returns promptly")
            .unwrap();
        assert_eq!(contention, Some(std::io::ErrorKind::WouldBlock));
        assert_eq!(
            std::fs::read(
                fixture
                    .config
                    .state_directory
                    .join("scout-script-result.json")
            )
            .unwrap(),
            bytes
        );
        drop(attempt);
        let replay = firmware_script_result(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &Instrumentation::noop(),
        )
        .await
        .unwrap();
        assert!(!replay.success && replay.error.contains("before firmware script dispatch"));
        assert_retry_blocked(&fixture, &task, &downloads).await;
        assert_eq!(
            std::fs::read(inputs.join("upgrade.sh")).unwrap(),
            b"partial script"
        );
    }

    /// Nonzero can follow a partial hardware mutation even after all processes exit.
    #[tokio::test]
    async fn script_failure_retains_evidence_and_blocks_a_new_task() {
        let script = r#"#!/bin/sh
printf modified > "$DOWNLOAD_DIR/mutation"
printf 'something went wrong' >&2
exit 42
"#;
        let (task, downloads) = counted_script_task(script).await;
        let fixture = FirmwareUpgradeFixture::new();
        let result = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;
        assert!(!result.success);
        assert_eq!(result.exit_code, 42);
        assert!(result.stderr.contains("something went wrong"));
        assert!(result.error.contains("operator reconciliation"));
        let inputs = fixture
            .retained_inputs()
            .expect("failed script retains its claim");
        assert_eq!(
            std::fs::read(inputs.join("downloads/mutation")).unwrap(),
            b"modified"
        );
        assert_eq!(
            std::fs::read(inputs.join("downloads/blob.bin")).unwrap(),
            b"checked-firmware"
        );
        assert!(
            result.error.contains(&inputs.display().to_string()),
            "{}",
            result.error
        );
        assert_retry_blocked(&fixture, &task, &downloads).await;
        let replay = firmware_script_result(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &Instrumentation::noop(),
        )
        .await
        .unwrap();
        assert_eq!(replay, result);
        assert_eq!(downloads.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    /// A helper spawn failure proves no script started, so a fresh task may run.
    #[tokio::test]
    async fn unavailable_supervisor_releases_claim_before_a_fresh_task() {
        use std::sync::atomic::Ordering;

        let (mut task, downloads) = counted_script_task("#!/bin/sh\nexit 0\n").await;
        let mut fixture = FirmwareUpgradeFixture::new();
        let helper = fixture.config.supervisor_path.clone();
        fixture.config.supervisor_path = Some(fixture.root.path().join("missing-supervisor"));
        let (result, logs) = capture_logs_async(handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        ))
        .await;
        let inputs = logs
            .iter()
            .find_map(|log| log.field("staged_inputs"))
            .map(std::path::PathBuf::from)
            .expect("recorded original staged inputs");
        assert!(
            !inputs.exists(),
            "the original fully staged attempt was removed"
        );
        assert!(
            result.error.contains(&inputs.display().to_string()),
            "{}",
            result.error
        );
        assert!(!result.success);
        assert!(result.error.contains("could not start"), "{}", result.error);
        assert!(
            !fixture
                .config
                .state_directory
                .join("mutation.json")
                .exists()
        );

        fixture.config.supervisor_path = helper;
        task.upgrade_task_id = "fresh-task-after-no-dispatch".into();
        let result = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &carbide_instrument::Instrumentation::noop(),
        )
        .await;
        assert!(result.success, "{}", result.error);
        assert_eq!(downloads.load(Ordering::SeqCst), 2);
    }

    /// Timeout, cancellation and failed output cleanup retain checked inputs.
    /// The supervisor must reap both independent PIDs, including after future drop.
    #[tokio::test]
    async fn interrupted_scripts_reap_descendants_and_retain_inputs() {
        #[derive(Clone, Copy)]
        enum Stop {
            Deadline,
            Cancellation,
            HeldOutput,
        }
        let cases = [
            ("deadline", Stop::Deadline),
            ("future cancellation", Stop::Cancellation),
            ("unconfirmed output cleanup", Stop::HeldOutput),
        ];
        for (scenario, stop) in cases {
            let script = r#"#!/bin/sh
sleep 60 &
printf '%s %s' "$$" "$!" > "$DOWNLOAD_DIR/pids"
printf diagnostic-out
printf diagnostic-err >&2
wait
"#;
            let (mut task, downloads) = counted_script_task(script).await;
            if !matches!(stop, Stop::Cancellation) {
                task.execution_timeout_seconds = 1;
            }
            let fixture = FirmwareUpgradeFixture::new();
            let client = reqwest::Client::new();
            let instrumentation = Instrumentation::noop();
            let mut execution = Box::pin(handle_firmware_upgrade(
                &client,
                &task,
                &fixture.config,
                &instrumentation,
            ));
            let ready = async {
                tokio::time::timeout(Duration::from_secs(5), async {
                    loop {
                        if let Some(inputs) = fixture.retained_inputs()
                            && let Ok(pids) = std::fs::read_to_string(inputs.join("downloads/pids"))
                            && pids.split_whitespace().count() == 2
                        {
                            break (inputs, pids);
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("script publishes shell and updater PIDs")
            };
            let (inputs, pids) = tokio::select! {
                result = &mut execution => panic!("{scenario}: script ended before readiness: {result:?}"),
                ready = ready => ready,
            };
            let held_writer = if matches!(stop, Stop::HeldOutput) {
                // This test owns the extra writer; no escaped process is needed
                // to prevent EOF after the supervised family has stopped.
                let leader = pids.split_whitespace().next().unwrap();
                Some(
                    std::fs::OpenOptions::new()
                        .write(true)
                        .open(format!("/proc/{leader}/fd/1"))
                        .unwrap(),
                )
            } else {
                None
            };
            match stop {
                Stop::Cancellation => drop(execution),
                Stop::Deadline | Stop::HeldOutput => {
                    let result = tokio::time::timeout(Duration::from_secs(15), execution)
                        .await
                        .expect("script failure and cleanup stay bounded");
                    for pid in pids.split_whitespace() {
                        assert!(
                            !std::path::Path::new("/proc").join(pid).exists(),
                            "{scenario}: process {pid} still exists at response"
                        );
                    }
                    assert!(!result.success, "{scenario}");
                    assert!(
                        result.error.contains(&inputs.display().to_string()),
                        "{}",
                        result.error
                    );
                    assert!(
                        result.error.contains("timed out"),
                        "{scenario}: {}",
                        result.error
                    );
                    assert_eq!(result.stdout, "diagnostic-out", "{scenario}");
                    assert_eq!(result.stderr, "diagnostic-err", "{scenario}");
                    if held_writer.is_some() {
                        assert!(
                            result
                                .error
                                .contains("descendant termination and output drain exceeded"),
                            "{}",
                            result.error
                        );
                    }
                }
            }
            // Keep the writer until after the response: releasing it early
            // would turn the failed cleanup case into ordinary completion.
            assert_eq!(
                std::fs::read(inputs.join("downloads/blob.bin")).unwrap(),
                b"checked-firmware",
                "{scenario}: inputs still exist before observing cleanup",
            );
            drop(held_writer);
            if matches!(stop, Stop::Cancellation) {
                tokio::time::timeout(Duration::from_secs(5), async {
                    while pids
                        .split_whitespace()
                        .any(|pid| std::path::Path::new("/proc").join(pid).exists())
                    {
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("shell and updater disappear independently after reaping");
            }
            assert_eq!(
                std::fs::read(inputs.join("downloads/blob.bin")).unwrap(),
                b"checked-firmware",
                "{scenario}"
            );
            assert_eq!(
                std::fs::read_to_string(inputs.join("upgrade.sh")).unwrap(),
                script,
                "{scenario}"
            );
            assert_retry_blocked(&fixture, &task, &downloads).await;
        }
    }

    #[tokio::test]
    async fn test_artifact_download_timeout_redacts_url_secret() {
        const SECRET: &str = "ARTIFACT_TIMEOUT_SECRET_MARKER";
        let script = "#!/bin/sh\necho ok";
        let app = Router::new()
            .route("/scripts/upgrade.sh", get(move || async move { script }))
            .route(
                "/firmware/slow.bin",
                get(|| async {
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    "firmware"
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let base = format!("http://{addr}");
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpld".into(),
            target_version: "1.0.0".into(),
            script: Some(script_artifact(&base, "/scripts/upgrade.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 0,
            file_artifacts: vec![FileArtifact {
                url: format!("{base}/firmware/slow.bin?token={SECRET}#{SECRET}"),
                sha256: sha256_hex("firmware"),
            }],
        };

        let result = handle_firmware_upgrade_for_test(&reqwest::Client::new(), &task).await;

        assert!(!result.success);
        assert!(result.error.contains("download timed out"));
        assert!(result.error.contains(&format!("{base}/firmware/slow.bin")));
        assert!(!result.error.contains(SECRET));
    }

    #[tokio::test]
    async fn test_script_receives_env_vars() {
        let script =
            "#!/bin/sh\necho \"comp=$COMPONENT_TYPE ver=$TARGET_VERSION dir=$DOWNLOAD_DIR\"";
        let base = start_file_server(vec![("/scripts/env.sh", script)]).await;

        let task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpldmb".into(),
            target_version: "3.4.5".into(),
            script: Some(script_artifact(&base, "/scripts/env.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![],
        };

        let result = handle_firmware_upgrade_for_test(&reqwest::Client::new(), &task).await;

        assert!(result.success, "error: {}", result.error);
        assert!(result.stdout.contains("comp=cpldmb"));
        assert!(result.stdout.contains("ver=3.4.5"));
        assert!(result.stdout.contains("dir="));
    }

    /// Scripts with distinct basenames retain argument order, direct
    /// DOWNLOAD_DIR paths, and the task directory as their working directory.
    #[tokio::test]
    async fn test_script_receives_artifacts_as_args_in_order() {
        let script = r#"#!/bin/sh
set -eu
echo "argc=$#"
echo "arg1=$(basename "$1")"
echo "arg2=$(basename "$2")"
test "$#" = "2"
test "$(readlink /proc/self/fd/0)" = "/dev/null"
test -f "$1"
test -f "$2"
test "$(basename "$1")" = "z-first.bin"
test "$(basename "$2")" = "a-second.bin"
test "$1" = "$DOWNLOAD_DIR/z-first.bin"
test "$2" = "$DOWNLOAD_DIR/a-second.bin"
test "$(cd "$DOWNLOAD_DIR" && pwd -P)" = "$PWD/downloads"
"#;
        let first_content = "first-binary-data";
        let second_content = "second-binary-data";
        let base = start_file_server(vec![
            ("/scripts/env.sh", script),
            ("/firmware/z-first.bin", first_content),
            ("/firmware/a-second.bin", second_content),
        ])
        .await;

        let mut task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpldmb".into(),
            target_version: "3.4.5".into(),
            script: Some(script_artifact(&base, "/scripts/env.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![
                FileArtifact {
                    url: format!("{base}/firmware/z-first.bin"),
                    sha256: sha256_hex(first_content),
                },
                FileArtifact {
                    url: format!("{base}/firmware/a-second.bin"),
                    sha256: sha256_hex(second_content),
                },
            ],
        };

        let client = reqwest::Client::new();
        let fixture = FirmwareUpgradeFixture::new();
        let instrumentation = Instrumentation::noop();
        let result =
            handle_firmware_upgrade(&client, &task, &fixture.config, &instrumentation).await;

        assert!(result.success, "error: {}", result.error);
        assert!(result.stdout.contains("argc=2"));
        assert!(result.stdout.contains("arg1=z-first.bin"));
        assert!(result.stdout.contains("arg2=a-second.bin"));

        // Reordering verified artifacts changes what the same script will execute.
        task.file_artifacts.swap(0, 1);
        let conflict = firmware_script_result(&client, &task, &fixture.config, &instrumentation)
            .await
            .unwrap_err();
        assert!(
            conflict
                .to_string()
                .contains("reused with different contents"),
            "{conflict}"
        );
    }

    #[tokio::test]
    async fn test_checksum_mismatch() {
        const SECRET: &str = "ARTIFACT_CHECKSUM_SECRET_MARKER";
        let fixture = FirmwareUpgradeFixture::new();
        let sentinel = fixture.root.path().join("executed");
        let script = r#"printf run > "$TARGET_VERSION""#;
        let marker = fixture.config.state_directory.join("mutation.json");
        let (inputs_tx, mut inputs_rx) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new()
            .route("/scripts/upgrade.sh", get(move || async move { script }))
            .route(
                "/firmware/fw.bin",
                get(move || {
                    // Observe the actual staging directory after script verification and before cleanup.
                    let claim: serde_json::Value =
                        serde_json::from_slice(&std::fs::read(&marker).unwrap()).unwrap();
                    let (_, path) = claim["device_identity"]
                        .as_str()
                        .unwrap()
                        .split_once(" inputs=")
                        .unwrap();
                    inputs_tx.send(std::path::PathBuf::from(path)).unwrap();
                    async { "actual-content" }
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

        let mut task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpld".into(),
            target_version: sentinel.to_str().unwrap().into(),
            script: Some(script_artifact(&base, "/scripts/upgrade.sh", script)),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![FileArtifact {
                url: format!("{base}/firmware/fw.bin?token={SECRET}#{SECRET}"),
                sha256: sha256_hex("wrong bytes"),
            }],
        };

        let result = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &Instrumentation::noop(),
        )
        .await;
        assert!(
            !inputs_rx
                .try_recv()
                .expect("observed artifact request")
                .exists()
        );
        assert!(!sentinel.exists());
        assert!(!result.success);
        assert!(result.error.contains("checksum mismatch"));
        assert!(result.error.contains(&format!("{base}/firmware/fw.bin")));
        assert!(!result.error.contains(SECRET));
        assert!(
            !fixture
                .config
                .state_directory
                .join("mutation.json")
                .exists(),
            "digest rejection happened before dispatch and released its own claim",
        );
        // The identical script writes the sentinel when the artifact digest matches.
        task.upgrade_task_id = "corrected-checksum".into();
        task.file_artifacts[0].sha256 = sha256_hex("actual-content");
        let ok = handle_firmware_upgrade(
            &reqwest::Client::new(),
            &task,
            &fixture.config,
            &Instrumentation::noop(),
        )
        .await;
        assert!(ok.success, "{}", ok.error);
        assert_eq!(std::fs::read(&sentinel).unwrap(), b"run");
    }

    #[tokio::test]
    async fn test_script_checksum_mismatch() {
        const SECRET: &str = "SCRIPT_CHECKSUM_SECRET_MARKER";
        let script = "#!/bin/sh\necho ok";
        let base = start_file_server(vec![("/scripts/upgrade.sh", script)]).await;

        let task = FirmwareUpgradeTask {
            upgrade_task_id: "test-upgrade-task-id".into(),
            component_type: "cpld".into(),
            target_version: "1.0.0".into(),
            script: Some(FileArtifact {
                url: format!("{base}/scripts/upgrade.sh?token={SECRET}#{SECRET}"),
                sha256: "bad_checksum".into(),
            }),
            execution_timeout_seconds: 30,
            artifact_download_timeout_seconds: 30,
            file_artifacts: vec![],
        };

        let result = handle_firmware_upgrade_for_test(&reqwest::Client::new(), &task).await;

        assert!(!result.success);
        assert!(result.error.contains("checksum mismatch for script"));
        assert!(result.error.contains(&format!("{base}/scripts/upgrade.sh")));
        assert!(!result.error.contains(SECRET));
    }

    #[tokio::test]
    async fn test_legacy_task_json_parses_to_rpc_task() {
        let json = serde_json::json!({
            "upgrade_task_id": "roundtrip-upgrade-task-id",
            "component_type": "cpld",
            "target_version": "1.2.3",
            "script": {
                "url": "http://example.com/script.sh",
                "sha256": "scripthash",
            },
            "execution_timeout_seconds": 300,
            "artifact_download_timeout_seconds": 120,
            "file_artifacts": [{
                "url": "http://example.com/fw.bin",
                "sha256": "abc123",
            }],
        });
        let parsed: FirmwareUpgradeTask = serde_json::from_value(json).unwrap();
        let script = parsed.script.as_ref().unwrap();

        assert_eq!(parsed.component_type, "cpld");
        assert_eq!(parsed.upgrade_task_id, "roundtrip-upgrade-task-id");
        assert_eq!(parsed.target_version, "1.2.3");
        assert_eq!(script.url, "http://example.com/script.sh");
        assert_eq!(script.sha256, "scripthash");
        assert_eq!(parsed.execution_timeout_seconds, 300);
        assert_eq!(parsed.artifact_download_timeout_seconds, 120);
        assert_eq!(parsed.file_artifacts.len(), 1);
        assert_eq!(parsed.file_artifacts[0].url, "http://example.com/fw.bin");
        assert_eq!(parsed.file_artifacts[0].sha256, "abc123");
    }
}
