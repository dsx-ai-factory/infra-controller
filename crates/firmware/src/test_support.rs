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

use std::collections::HashMap;
use std::fs;
use std::net::Ipv4Addr;
use std::os::unix::fs::symlink;
use std::sync::{Mutex, mpsc};
use std::time::Duration;

use model::firmware::{Firmware, FirmwareComponent, FirmwareComponentType, FirmwareEntry};
use regex::Regex;
use temp_dir::TempDir;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

const UPGRADE_SCRIPT: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/upgrade.sh");
const SCRIPT_WATCHDOG: Duration = Duration::from_secs(30);

/// `ScriptFixture` owns the script link, its release settings, and the private listener.
/// Keep it until the script finishes; it does not own the launched process.
pub struct ScriptFixture {
    _directory: TempDir,
    listener: TcpListener,
}

impl ScriptFixture {
    /// `wait_until_started` waits up to 30 seconds for the script to accept its
    /// BMC IP's `192` prefix and connect.
    ///
    /// Keep the stream open while checking pending state, then write a newline
    /// to release the script. Closing it without a newline makes the script fail.
    /// The shell separately times out 30 seconds after connecting.
    /// Returns `TimedOut` if no script connects, or the listener's I/O error.
    /// Requires a Tokio runtime with I/O and time enabled.
    pub async fn wait_until_started(&self) -> std::io::Result<TcpStream> {
        let (connection, _) =
            tokio::time::timeout(SCRIPT_WATCHDOG, self.listener.accept()).await??;
        Ok(connection)
    }
}

/// `script_setup` creates firmware configuration with a shell script that waits
/// for release through the returned fixture.
///
/// Requires a Tokio runtime with I/O enabled and the executable script under
/// `tests/fixtures` in the firmware crate at its build-time path.
/// Panics if listener registration, temporary-directory creation, or script setup fails.
pub fn script_setup() -> (ScriptFixture, HashMap<String, Firmware>) {
    script_setup_with_read_timeout(SCRIPT_WATCHDOG)
}

fn script_setup_with_read_timeout(
    read_timeout: Duration,
) -> (ScriptFixture, HashMap<String, Firmware>) {
    let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .expect("bind firmware script listener");
    listener
        .set_nonblocking(true)
        .expect("make firmware script listener nonblocking");
    let port = listener.local_addr().unwrap().port();
    let listener = TcpListener::from_std(listener).expect("register firmware script listener");
    let tmpdir = TempDir::with_prefix("test_script_upgrade").unwrap();
    let script = tmpdir.path().join("upgrade.sh");
    // Another test can fork while setup is writing and inherit the writer.
    // Executing that inode would fail with ETXTBSY, so write only the settings.
    fs::write(
        tmpdir.path().join("release-settings"),
        format!("{port} {}\n", read_timeout.as_secs_f64()),
    )
    .expect("write firmware script release settings");
    symlink(UPGRADE_SCRIPT, &script).expect("link firmware test script");

    let config = HashMap::from([(
        "1".to_string(),
        Firmware {
            vendor: bmc_vendor::BMCVendor::Dell,
            model: "PowerEdge R750".to_string(),
            explicit_start_needed: false,
            components: HashMap::from([(
                FirmwareComponentType::Bmc,
                FirmwareComponent {
                    current_version_reported_as: Some(Regex::new("^Installed-.*__iDRAC.").unwrap()),
                    preingest_upgrade_when_below: Some("1234".to_string()),
                    version_format: None,
                    known_firmware: vec![FirmwareEntry::standard_script(
                        "1234",
                        script.to_str().unwrap(),
                    )],
                },
            )]),
            ordering: vec![FirmwareComponentType::Uefi, FirmwareComponentType::Bmc],
        },
    )]);

    (
        ScriptFixture {
            _directory: tmpdir,
            listener,
        },
        config,
    )
}

/// Pause preparation, physical open or checksum verification at a known point in a test.
#[derive(Default)]
pub struct CacheGates {
    /// Pause a started preparation after it signals its readiness.
    pub prepared: CacheGate,
    /// Pause physical open while the cache state mutex is held.
    pub open: CacheGate,
    /// Pause before reading a leased descriptor for SHA-256, outside the cache mutex.
    pub verify: CacheGate,
}

/// A one-shot rendezvous with a physical cache worker.
#[derive(Default)]
pub struct CacheGate(Mutex<Option<(oneshot::Sender<()>, mpsc::Receiver<()>)>>);

impl CacheGate {
    /// The receiver reports arrival. Dropping or sending to the sender resumes work.
    pub fn pause(&self) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (arrive, arrived) = oneshot::channel();
        let (release, released) = mpsc::channel();
        *self.0.lock().expect("firmware test gate") = Some((arrive, released));
        (arrived, release)
    }

    pub(crate) fn run(&self) {
        let gate = self.0.lock().expect("firmware test gate").take();
        if let Some((arrive, release)) = gate {
            arrive.send(()).ok();
            match release.recv_timeout(Duration::from_secs(15)) {
                Ok(()) | Err(mpsc::RecvTimeoutError::Disconnected) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => panic!("firmware test gate timed out"),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::process::{ExitStatus, Stdio};

    use tokio::io::AsyncWriteExt;
    use tokio::process::{Child, Command};

    use super::*;

    fn configured_script(config: &HashMap<String, Firmware>) -> &Path {
        config["1"].components[&FirmwareComponentType::Bmc].known_firmware[0]
            .script
            .as_deref()
            .expect("configured fixture script")
    }

    fn spawn_script(config: &HashMap<String, Firmware>, bmc_ip: &str) -> Child {
        Command::new(configured_script(config))
            .env("BMC_IP", bmc_ip)
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .expect("start fixture script")
    }

    async fn fail_script(child: &mut Child, reason: String) -> ! {
        let cleanup = tokio::time::timeout(Duration::from_secs(10), child.kill()).await;
        panic!("{reason}; fixture script cleanup: {cleanup:?}");
    }

    async fn accept_script(fixture: &ScriptFixture, child: &mut Child) -> TcpStream {
        tokio::select! {
            result = fixture.wait_until_started() => match result {
                Ok(connection) => connection,
                Err(error) => {
                    fail_script(child, format!("accept fixture script connection: {error}")).await;
                }
            },
            result = child.wait() => {
                fail_script(child, format!("fixture script exited before connecting: {result:?}")).await;
            }
        }
    }

    async fn wait_for_script_exit(child: &mut Child) -> ExitStatus {
        // Bound completion separately from the shell's read timeout.
        match tokio::time::timeout(Duration::from_secs(10), child.wait()).await {
            Ok(Ok(status)) => status,
            result => {
                fail_script(
                    child,
                    format!("wait for fixture script completion: {result:?}"),
                )
                .await;
            }
        }
    }

    async fn write_script_release(connection: &mut TcpStream, child: &mut Child, bytes: &[u8]) {
        match tokio::time::timeout(SCRIPT_WATCHDOG, connection.write_all(bytes)).await {
            Ok(Ok(())) => {}
            result => {
                fail_script(child, format!("write fixture script release: {result:?}")).await;
            }
        }
    }

    #[tokio::test]
    async fn fixture_links_to_the_checked_in_executable() {
        let (_fixture, config) = script_setup();
        let target = fs::read_link(configured_script(&config)).expect("read firmware script link");
        assert_eq!(target, Path::new(UPGRADE_SCRIPT));
    }

    #[tokio::test]
    async fn script_succeeds_after_newline_release() {
        let (fixture, config) = script_setup();
        let mut child = spawn_script(&config, "192.0.2.1");
        let mut connection = accept_script(&fixture, &mut child).await;
        assert!(
            child
                .try_wait()
                .expect("check pending fixture script")
                .is_none()
        );
        write_script_release(&mut connection, &mut child, b"release\n").await;
        let status = wait_for_script_exit(&mut child).await;
        assert!(status.success(), "{status}");
        // Success must come from the newline, while EOF is still impossible.
        drop(connection);
    }

    #[tokio::test]
    async fn script_rejects_eof_without_a_newline() {
        for release in [b"".as_slice(), b"unfinished".as_slice()] {
            let (fixture, config) = script_setup();
            let mut child = spawn_script(&config, "192.0.2.1");
            let mut connection = accept_script(&fixture, &mut child).await;
            write_script_release(&mut connection, &mut child, release).await;
            drop(connection);
            let status = wait_for_script_exit(&mut child).await;
            // EOF is status 1; Bash's read watchdog exits with a status above 128.
            assert_eq!(status.code(), Some(1), "release: {release:?}");
        }
    }

    #[tokio::test]
    async fn script_times_out_without_a_release() {
        let (fixture, config) = script_setup_with_read_timeout(Duration::from_millis(100));
        let mut child = spawn_script(&config, "192.0.2.1");
        // The read timeout may expire before this task is scheduled again.
        // Accept its queued connection even if the child has already exited.
        let connection = match fixture.wait_until_started().await {
            Ok(connection) => connection,
            Err(error) => {
                fail_script(
                    &mut child,
                    format!("accept fixture script connection: {error}"),
                )
                .await;
            }
        };
        let status = wait_for_script_exit(&mut child).await;
        assert!(status.code().is_some_and(|code| code > 128), "{status}");
        // Keep the connection open until exit, so EOF cannot satisfy this case.
        drop(connection);
    }

    #[tokio::test]
    async fn script_rejects_invalid_bmc_ip_before_connecting() {
        // A bad BMC IP must fail before opening the release connection.
        let (fixture, config) = script_setup();
        let mut child = spawn_script(&config, "198.51.100.192");
        assert_eq!(wait_for_script_exit(&mut child).await.code(), Some(1));
        // Reap first, then inspect the nonblocking backlog so exit and accept
        // readiness cannot race each other.
        let listener = fixture.listener.into_std().expect("take release listener");
        assert_eq!(
            listener
                .accept()
                .expect_err("invalid BMC IP must not connect")
                .kind(),
            std::io::ErrorKind::WouldBlock
        );
    }
}
