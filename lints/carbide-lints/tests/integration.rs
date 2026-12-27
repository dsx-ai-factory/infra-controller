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
use std::process::Command;

#[test]
fn driver_runs_and_emits_expected_lint() {
    // Path to the fixture crate
    let manifest_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("app")
        .join("Cargo.toml");

    let stderr_fixture_path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join("app")
        .join("src")
        .join("main.stderr");

    let expected_stderr =
        std::fs::read_to_string(&stderr_fixture_path).expect("Could not read main.stderr");

    // Path to the just-built compiler driver binary
    let driver = env!("CARGO_BIN_EXE_carbide-lints");

    // Optionally isolate target dir so we don't fight with main workspace targets
    let target_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("target")
        .join("driver_tests");

    let cargo = std::env::var("CARGO").expect("Cargo should set $CARGO to the running binary");

    let clean_status = Command::new(&cargo)
        .arg("clean")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .arg("-p")
        .arg("sqlx_app")
        .env("CARGO_TARGET_DIR", &target_dir)
        .status()
        .expect("failed to clean sqlx_app fixture");
    assert!(clean_status.success(), "failed to clean sqlx_app fixture");

    let output = Command::new(cargo)
        .arg("check")
        .arg("--locked")
        .arg("--manifest-path")
        .arg(&manifest_path)
        .env("RUSTC", driver)
        .env("CARGO_TARGET_DIR", &target_dir)
        .output()
        .expect("failed to run cargo check with carbide-lints");

    let stderr = String::from_utf8_lossy(&output.stderr);
    let relevant_stderr = stderr
        .lines()
        .skip_while(|l| !l.contains("Checking sqlx_app ")) // last line before our stderr
        .skip(1) // skip that line
        .collect::<Vec<_>>()
        .join("\n");

    let diff =
        similar::TextDiff::from_lines(expected_stderr.trim_end(), relevant_stderr.trim_end())
            .unified_diff()
            .context_radius(3)
            .header("expected", "output")
            .to_string();

    // Now assert on stderr
    assert!(
        diff.is_empty(),
        "Compiler output did not match expected. Diff:\n\n{diff}"
    );
}

#[test]
fn crate_level_txn_allows_are_test_only() {
    let test_dir =
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("target/driver_tests/crate_level_allow");
    std::fs::create_dir_all(&test_dir).expect("create crate_level_allow test dir");
    std::fs::write(
        test_dir.join("allows.rs"),
        r#"#![cfg_attr(test, allow(txn_held_across_await, txn_without_commit))]
#![cfg_attr(feature = "test-support", allow(txn_held_across_await, reason = "fixtures"))]
"#,
    )
    .expect("write allows.rs");

    for (args, allowed) in [
        (&[][..], true),
        (&["--test"], true),
        (&["--cfg", r#"feature="test-support""#], false),
    ] {
        let out = Command::new(env!("CARGO_BIN_EXE_carbide-lints"))
            .current_dir(&test_dir)
            .args([
                "--crate-type=lib",
                "--edition=2024",
                "-Dwarnings",
                "--emit=metadata",
            ])
            .args(args)
            .arg("allows.rs")
            .env("CARGO_PRIMARY_PACKAGE", "1")
            .output()
            .expect("run carbide-lints");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.success(), allowed, "{args:?}: {stderr}");
        if !allowed {
            assert!(stderr.contains("txn_lint_crate_level_allow"), "{stderr}");
        }
    }
}
