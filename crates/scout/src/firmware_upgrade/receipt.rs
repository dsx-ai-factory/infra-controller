// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Recover the current Core script request across Scout restarts on the same state root.
//! The hardware claim protects the host independently of these status records.

use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, Read, Write};
use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use libmlx::firmware::operation::SupervisorConfig;
use prost::Message;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tempfile::NamedTempFile;

use super::{FirmwareUpgradeResult, FirmwareUpgradeTask};

const FILE_NAME: &str = "scout-script-result.json";
const MAX_RECEIPT_BYTES: usize = 64 * 1024;
const MAX_TASK_ID_BYTES: usize = 512;

#[derive(Debug, thiserror::Error)]
#[error("{operation} in MLX_FIRMWARE_STATE_DIRECTORY: {source}")]
struct ReceiptError {
    operation: &'static str,
    #[source]
    source: io::Error,
}

fn context(operation: &'static str, error: io::Error) -> io::Error {
    io::Error::new(
        error.kind(),
        ReceiptError {
            operation,
            source: error,
        },
    )
}

/// The directory lock keeps the saved results current from the confirming Core
/// request through dispatch and checkpointing. Every Scout writer uses this lock.
pub(crate) struct ScriptPoll {
    directory: File,
    path: PathBuf,
    reports: Reports,
    dispatch_record_replaced: bool,
    #[cfg(test)]
    paused_write: Option<(usize, std::sync::mpsc::Receiver<()>)>,
}

impl ScriptPoll {
    /// Hold the selected write while a real service pass expires and polls Core again.
    #[cfg(test)]
    pub(crate) fn pause_write(&mut self, number: usize) -> std::sync::mpsc::Sender<()> {
        let (release, gate) = std::sync::mpsc::channel();
        self.paused_write = Some((number, gate));
        release
    }

    pub(crate) fn begin(config: &SupervisorConfig) -> io::Result<Self> {
        let root = &config.state_directory;
        let directory = config
            .open_state_directory()
            .map_err(|e| context("open private firmware state directory", e))?;
        directory
            .try_lock()
            .map_err(|e| context("lock Scout firmware script results", e.into()))?;
        let path = root.join(FILE_NAME);
        let reports =
            read_reports(&path).map_err(|e| context("read Scout firmware script results", e))?;
        Ok(Self {
            directory,
            path,
            reports,
            dispatch_record_replaced: false,
            #[cfg(test)]
            paused_write: None,
        })
    }
}

/// A task rejected before acquisition can also lose its status reply. Keep its
/// result alongside the attempt that still owns the hardware or awaits reporting.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Reports {
    // Both slots are written on every save. A missing key could hide another task.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    attempt: Option<ScriptRecord>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    rejected: Option<ScriptRecord>,
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ScriptRecord {
    task_id: String,
    task_sha256: String,
    // A writer always includes this field. Only an explicit null records an unknown outcome.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    result: Option<FirmwareUpgradeResult>,
}

/// Hold the non-waiting directory lock through preparation, dispatch and cleanup.
/// The hardware claim separately excludes effects after an interrupted task.
pub(super) struct ScriptReceipt<'a> {
    // A pending blocking write owns the flock, including after its waiter is cancelled.
    storage: Option<ScriptPoll>,
    write_timed_out: bool,
    task: &'a FirmwareUpgradeTask,
    digest: String,
}

impl Drop for ScriptPoll {
    fn drop(&mut self) {
        // A concurrently forked child can briefly inherit this open file description
        // before exec. Release the flock when the owning Scout finishes the action.
        if let Err(error) = self.directory.unlock() {
            tracing::warn!(%error, "could not unlock Scout firmware script results");
        }
    }
}

impl<'a> ScriptReceipt<'a> {
    pub(super) fn new(storage: ScriptPoll, task: &'a FirmwareUpgradeTask) -> io::Result<Self> {
        if task.upgrade_task_id.len() > MAX_TASK_ID_BYTES || task.upgrade_task_id.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "firmware script task ID must contain 1 to 512 bytes",
            ));
        }
        Ok(Self {
            storage: Some(storage),
            write_timed_out: false,
            task,
            digest: hex::encode(Sha256::digest(task.encode_to_vec())),
        })
    }

    pub(super) fn completed(&self) -> io::Result<Option<FirmwareUpgradeResult>> {
        let storage = self
            .storage
            .as_ref()
            .ok_or_else(|| io::Error::other("firmware receipt writer stopped"))?;
        let record = [&storage.reports.attempt, &storage.reports.rejected]
            .into_iter()
            .flatten()
            .find(|r| r.task_id == self.task.upgrade_task_id);
        if let Some(record) = record {
            if record.task_sha256 != self.digest {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "firmware task ID reused with different contents",
                ));
            }
            let Some(result) = &record.result else {
                let root = storage
                    .path
                    .parent()
                    .expect("receipt has a state directory");
                return Err(io::Error::other(format!(
                    "firmware script {} has no confirmed outcome; inspect the firmware state in {} for any hardware claim and staged inputs before recovery",
                    self.task.upgrade_task_id,
                    super::claim_location(root, self.task)
                )));
            };
            return Ok(Some(result.clone()));
        }
        Ok(None)
    }

    fn record(&self, result: Option<&FirmwareUpgradeResult>) -> ScriptRecord {
        ScriptRecord {
            task_id: self.task.upgrade_task_id.to_owned(),
            task_sha256: self.digest.clone(),
            result: result.cloned(),
        }
    }

    /// Move the locked directory to the blocking writer. Cancellation drops
    /// only the waiter. A late rename still holds exclusion until the writer exits.
    async fn with_storage<T: Send + 'static>(
        &mut self,
        write: impl FnOnce(&mut ScriptPoll) -> io::Result<T> + Send + 'static,
    ) -> io::Result<T> {
        let mut storage = self
            .storage
            .take()
            .ok_or_else(|| io::Error::other("firmware receipt writer stopped"))?;
        let wait = crate::service::POLL_INTERVAL;
        #[cfg(test)]
        let wait = if matches!(storage.paused_write, Some((1, _))) {
            std::time::Duration::from_millis(200)
        } else {
            wait
        };
        let writer = tokio::task::spawn_blocking(move || {
            #[cfg(test)]
            if let Some((number, gate)) = storage.paused_write.as_mut() {
                *number -= 1;
                if *number == 0 {
                    gate.recv_timeout(std::time::Duration::from_secs(10))
                        .unwrap();
                    storage.paused_write = None;
                }
            }
            let result = write(&mut storage);
            (storage, result)
        });
        let (storage, result) = tokio::time::timeout(wait, writer)
            .await
            .map_err(|_| {
                self.write_timed_out = true;
                io::Error::new(
                    io::ErrorKind::TimedOut,
                    "firmware script receipt write timed out; poll again for the saved result",
                )
            })?
            .map_err(io::Error::other)?;
        self.storage = Some(storage);
        result.map_err(|error| super::redact_receipt_error(error, self.task))
    }

    pub(super) fn write_timed_out(&self) -> bool {
        self.write_timed_out
    }

    /// Keep the claim if a restarted Scout could see this invocation's unknown outcome.
    pub(super) fn dispatch_record_replaced(&self) -> bool {
        self.storage
            .as_ref()
            .is_none_or(|poll| poll.dispatch_record_replaced)
    }

    /// A new attempt supersedes the previous rejection. None marks a possible dispatch
    /// whose outcome is still unknown.
    pub(super) async fn save_attempt(
        &mut self,
        result: Option<&FirmwareUpgradeResult>,
    ) -> io::Result<()> {
        let record = self.record(result);
        self.with_storage(move |storage| {
            storage.replace_attempt(record)?;
            storage.sync_directory()
        })
        .await
    }

    /// Cleanup refines a terminal result that is already durable. Only a failed
    /// replacement leaves that earlier checkpoint authoritative.
    pub(super) async fn save_cleanup_result(
        &mut self,
        result: FirmwareUpgradeResult,
        checkpoint: FirmwareUpgradeResult,
    ) -> io::Result<FirmwareUpgradeResult> {
        let record = self.record(Some(&result));
        let before_rename_error = self
            .with_storage(move |poll| {
                if let Err(error) = poll.replace_attempt(record) {
                    return Ok(Some(error));
                }
                if let Err(error) = poll.sync_directory() {
                    tracing::warn!(%error, "could not sync firmware script cleanup status");
                    // A later Scout can already see the rename. If its contents cannot be
                    // confirmed now, defer the report until the next poll can read them.
                    poll.reports = read_reports(&poll.path)
                        .map_err(|e| context("read Scout firmware script results", e))?;
                }
                Ok(None)
            })
            .await?;
        if let Some(error) = before_rename_error {
            let error = super::redact_receipt_error(error, self.task);
            tracing::warn!(%error, upgrade_task_id = %self.task.upgrade_task_id,
                "could not replace firmware script cleanup status");
            return Ok(checkpoint);
        }
        self.completed()?
            .ok_or_else(|| io::Error::other("missing firmware script cleanup result"))
    }

    pub(super) async fn save_rejection(
        &mut self,
        result: &FirmwareUpgradeResult,
    ) -> io::Result<()> {
        let record = self.record(Some(result));
        self.with_storage(move |storage| {
            storage.reports.rejected = Some(record);
            storage.replace()?;
            storage.sync_directory()
        })
        .await
    }
}

impl ScriptPoll {
    fn replace_attempt(&mut self, record: ScriptRecord) -> io::Result<()> {
        let marking_dispatch = record.result.is_none();
        self.reports.attempt = Some(record);
        self.reports.rejected = None;
        self.replace()?;
        self.dispatch_record_replaced |= marking_dispatch;
        Ok(())
    }

    fn sync_directory(&self) -> io::Result<()> {
        self.directory
            .sync_all()
            .map_err(|e| context("sync Scout firmware script results", e))
    }

    fn replace(&self) -> io::Result<()> {
        let bytes = serde_json::to_vec(&self.reports)?;
        if bytes.len() > MAX_RECEIPT_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "oversized Scout firmware script receipt",
            ));
        }
        let write = || -> io::Result<()> {
            let mut file =
                NamedTempFile::new_in(self.path.parent().expect("receipt has a state directory"))?;
            file.as_file()
                .set_permissions(Permissions::from_mode(0o600))?;
            file.write_all(&bytes)?;
            file.as_file().sync_all()?;
            file.persist(&self.path)?;
            Ok(())
        };
        write().map_err(|e| context("persist Scout firmware script results", e))
    }
}

fn read_reports(path: &Path) -> io::Result<Reports> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(nix::libc::O_NOFOLLOW | nix::libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(Reports::default());
        }
        Err(error) => return Err(error),
    };
    let metadata = file.metadata()?;
    if !metadata.is_file()
        || metadata.nlink() != 1
        || metadata.mode() & 0o7777 != 0o600
        || metadata.uid() != nix::unistd::geteuid().as_raw()
    {
        return Err(io::Error::other("unsafe Scout firmware script receipt"));
    }
    let mut bytes = Vec::new();
    (&file)
        .take(MAX_RECEIPT_BYTES as u64 + 1)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_RECEIPT_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "oversized Scout firmware script receipt",
        ));
    }
    let reports: Reports = serde_json::from_slice(&bytes)?;
    if reports.attempt.is_none() && reports.rejected.is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "no firmware script result in existing receipt",
        ));
    }
    if reports.rejected.as_ref().is_some_and(|r| {
        r.result.as_ref().is_none_or(|s| s.success)
            || reports
                .attempt
                .as_ref()
                .is_some_and(|a| a.task_id == r.task_id)
    }) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid firmware script rejection",
        ));
    }
    for record in [&reports.attempt, &reports.rejected].into_iter().flatten() {
        if record.task_id.is_empty()
            || record.task_id.len() > MAX_TASK_ID_BYTES
            || record.task_sha256.len() != 64
            || !record
                .task_sha256
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            || record.result.as_ref().is_some_and(|r| {
                (r.success && r.exit_code != 0)
                    || [&r.stdout, &r.stderr, &r.error]
                        .into_iter()
                        .any(|s| s.len() > crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE)
            })
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "invalid firmware script record",
            ));
        }
    }
    Ok(reports)
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    /// After cleanup, a failed rewrite must report the same terminal result as a restarted Scout.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn cleanup_save_failure_reports_the_recoverable_result() {
        use super::super::FirmwareUpgradeFixture;

        let fixture = FirmwareUpgradeFixture::new();
        let config = &fixture.config;
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "done".into(),
            ..Default::default()
        };
        let result = FirmwareUpgradeResult {
            success: true,
            exit_code: 0,
            stdout: "flashed".into(),
            stderr: String::new(),
            error: String::new(),
        };
        let checkpoint = result.with_cleanup_diagnostic("cleanup unconfirmed");
        let mut receipt = ScriptReceipt::new(ScriptPoll::begin(config).unwrap(), &task).unwrap();
        receipt.save_attempt(Some(&checkpoint)).await.unwrap();

        // No new tempfile can be created, so the original receipt survives the failed write.
        let moved = fixture.root.path().join("moved");
        std::fs::rename(&config.state_directory, &moved).unwrap();
        let reported = receipt
            .save_cleanup_result(result.clone(), checkpoint.clone())
            .await
            .unwrap();
        std::fs::rename(moved, &config.state_directory).unwrap();
        drop(receipt);
        let mut receipt = ScriptReceipt::new(ScriptPoll::begin(config).unwrap(), &task).unwrap();
        assert_eq!(reported, checkpoint);
        assert_eq!(receipt.completed().unwrap(), Some(reported));

        // An O_PATH descriptor lets rename succeed but rejects directory fsync. Retain
        // the real directory lock while injecting the fault into the sync operation.
        let no_sync = OpenOptions::new()
            .read(true)
            .custom_flags(nix::libc::O_PATH)
            .open(&config.state_directory)
            .unwrap();
        let locked = std::mem::replace(&mut receipt.storage.as_mut().unwrap().directory, no_sync);
        // An unreadable replacement plus a sync error cannot authorize reporting
        // the old checkpoint. Feed the real reader an inconsistent result.
        let invalid = FirmwareUpgradeResult {
            exit_code: 1,
            ..result.clone()
        };
        let error = receipt
            .save_cleanup_result(invalid, checkpoint.clone())
            .await
            .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(error.to_string().contains("invalid firmware script record"));
        let reported = receipt
            .save_cleanup_result(result.clone(), checkpoint)
            .await
            .unwrap();
        receipt.storage.as_mut().unwrap().directory = locked;
        drop(receipt);
        let receipt = ScriptReceipt::new(ScriptPoll::begin(config).unwrap(), &task).unwrap();
        assert_eq!(reported, result);
        assert_eq!(receipt.completed().unwrap(), Some(reported));
    }

    /// A slow checkpoint must leave Scout's current-thread runtime available.
    /// Cancelling its waiter must keep the real lock through the late rename.
    #[tokio::test]
    async fn cancelled_waiter_leaves_receipt_with_the_writer() {
        use std::time::Duration;

        use super::super::FirmwareUpgradeFixture;

        let fixture = FirmwareUpgradeFixture::new();
        let task = FirmwareUpgradeTask {
            upgrade_task_id: "pending".into(),
            ..Default::default()
        };
        let mut receipt =
            ScriptReceipt::new(ScriptPoll::begin(&fixture.config).unwrap(), &task).unwrap();
        let unknown = receipt.record(None);
        let (entered, running) = tokio::sync::oneshot::channel();
        let (release, gate) = std::sync::mpsc::channel();
        let mut write = Box::pin(receipt.with_storage(move |poll| {
            entered.send(()).unwrap();
            gate.recv_timeout(Duration::from_secs(5))
                .expect("async heartbeat must release the worker");
            poll.replace_attempt(unknown)?;
            poll.sync_directory()
        }));
        tokio::select! {
            _ = running => {}
            result = &mut write => panic!("checkpoint returned before the heartbeat: {result:?}"),
        }
        // An independent task on this single-thread runtime must still run.
        let contender = fixture.config.clone();
        let heartbeat = tokio::spawn(async move {
            ScriptPoll::begin(&contender)
                .err()
                .map(|error| error.kind())
        });
        assert_eq!(heartbeat.await.unwrap(), Some(io::ErrorKind::WouldBlock));
        // Cancelling the waiter must not release a writer still inside the syscall.
        drop(write);
        drop(receipt);
        assert_eq!(
            ScriptPoll::begin(&fixture.config).err().unwrap().kind(),
            io::ErrorKind::WouldBlock
        );
        release.send(()).unwrap();
        let reopened = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match ScriptPoll::begin(&fixture.config) {
                    Ok(poll) => break poll,
                    Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                        tokio::task::yield_now().await
                    }
                    Err(error) => panic!("cannot reopen receipt: {error}"),
                }
            }
        })
        .await
        .expect("the writer must release the lock after saving");
        let error = ScriptReceipt::new(reopened, &task)
            .unwrap()
            .completed()
            .unwrap_err();
        assert!(error.to_string().contains("no confirmed outcome"));
    }

    /// Damage to any stored task must block a different task from starting on the same host.
    #[test]
    fn stored_results_must_be_consistent_before_a_new_task_can_run() {
        let file = NamedTempFile::new().unwrap();
        file.as_file()
            .set_permissions(Permissions::from_mode(0o600))
            .unwrap();
        let record = json!({
            "task_id":"old", "task_sha256":"0".repeat(64),
            "result":{"success":false,"exit_code":7,"stdout":"","stderr":"partial","error":"failed"}
        });
        let mut missing_result = record.clone();
        missing_result.as_object_mut().unwrap().remove("result");
        let mut bad_digest = record.clone();
        bad_digest["task_sha256"] = json!("missing digest");
        let mut oversized_field = record.clone();
        oversized_field["result"]["stderr"] =
            json!("x".repeat(crate::MAX_FIRMWARE_UPGRADE_STATUS_FIELD_SIZE + 1));
        let mut bad_exit = record.clone();
        bad_exit["result"]["success"] = json!(true);
        let control = json!({"attempt":record, "rejected":null}).to_string();
        std::fs::write(file.path(), &control).unwrap();
        assert!(read_reports(file.path()).is_ok());
        std::fs::write(
            file.path(),
            json!({"attempt":null, "rejected":record}).to_string(),
        )
        .unwrap();
        assert!(read_reports(file.path()).is_ok());
        for (reason, bytes) in [
            ("missing attempt", json!({"rejected":record}).to_string()),
            ("missing rejection", json!({"attempt":record}).to_string()),
            (
                "missing result",
                json!({"attempt":missing_result, "rejected":null}).to_string(),
            ),
            (
                "invalid digest",
                json!({"attempt":bad_digest, "rejected":null}).to_string(),
            ),
            (
                "duplicate task",
                json!({"attempt":record, "rejected":record}).to_string(),
            ),
            (
                "invalid success",
                json!({"attempt":bad_exit, "rejected":null}).to_string(),
            ),
            (
                "unbounded status field",
                json!({"attempt":oversized_field, "rejected":null}).to_string(),
            ),
            ("oversized receipt", " ".repeat(MAX_RECEIPT_BYTES + 1)),
        ] {
            std::fs::write(file.path(), &bytes).unwrap();
            let result = read_reports(file.path());
            assert_eq!(
                result.err().unwrap().kind(),
                io::ErrorKind::InvalidData,
                "{reason}"
            );
            assert_eq!(
                std::fs::read(file.path()).unwrap(),
                bytes.as_bytes(),
                "{reason}"
            );
        }
        // Filesystem trust must be checked even for semantically valid data.
        std::fs::write(file.path(), &control).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(file.path(), &alias).unwrap();
        assert_eq!(
            read_reports(&alias).err().unwrap().raw_os_error(),
            Some(nix::libc::ELOOP)
        );
        std::fs::remove_file(&alias).unwrap();
        std::fs::hard_link(file.path(), &alias).unwrap();
        assert!(
            read_reports(file.path())
                .err()
                .unwrap()
                .to_string()
                .contains("unsafe")
        );
        std::fs::remove_file(&alias).unwrap();
        file.as_file()
            .set_permissions(Permissions::from_mode(0o644))
            .unwrap();
        assert!(
            read_reports(file.path())
                .err()
                .unwrap()
                .to_string()
                .contains("unsafe")
        );
        assert_eq!(std::fs::read_to_string(file.path()).unwrap(), control);
    }
}
