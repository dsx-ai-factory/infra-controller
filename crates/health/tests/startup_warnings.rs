/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 */

use std::process::Stdio;
use std::time::Duration;

use tokio::process::Command;

#[tokio::test]
async fn startup_logs_ignored_subsection_warnings() {
    for (mode, ignored) in [("periodic", "sse"), ("sse", "periodic")] {
        let directory = tempfile::tempdir().unwrap();
        let config = directory.path().join("health.toml");
        std::fs::write(
            &config,
            format!(
                r#"
[endpoint_sources.nico_api]
enabled = false
[metrics]
endpoint = "127.0.0.1:0"
[collectors.logs]
mode = "{mode}"
[collectors.logs.auto]
[collectors.logs.sse]
[collectors.logs.periodic]
"#
            ),
        )
        .unwrap();

        // No endpoint sources lets the real startup path exit without contacting a BMC.
        let output = tokio::time::timeout(
            Duration::from_secs(30),
            Command::new(env!("CARGO_BIN_EXE_forge-hw-health"))
                .arg(&config)
                .env_clear()
                .env("RUST_LOG", "info")
                .stdin(Stdio::null())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .kill_on_drop(true)
                .output(),
        )
        .await;
        let output = output
            .expect("startup must exit within 30 seconds")
            .unwrap();
        let logs = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{mode}: {logs}\n{stderr}");
        assert!(
            stderr.contains("no endpoint sources configured"),
            "{mode}: {logs}\n{stderr}"
        );
        for section in ["auto", ignored] {
            assert!(
                logs.lines().any(|line| {
                    line.contains("level=WARN")
                        && line.contains(&format!("[collectors.logs.{section}]"))
                        && line.contains("is set but ignored when mode")
                }),
                "{mode}: missing ignored {section} warning: {logs}\n{stderr}"
            );
        }
    }
}
