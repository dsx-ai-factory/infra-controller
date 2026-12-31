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
#![cfg_attr(not(test), deny(dead_code_pub_in_binary))]

use std::process::ExitCode;

use clap::Parser;

#[cfg(target_os = "linux")]
mod verify;

/// Check NICo MakeCredential against a TPM 2.0 device without running NICo.
///
/// Creates transient RSA-2048 endorsement and attestation keys and checks the
/// AK Name. Uses NICo's SHA-256 and AES-128-CFB profile to wrap a fresh credential.
/// Succeeds only if TPM2_ActivateCredential returns the original credential.
/// This check does not validate the EK certificate or boot measurements.
///
/// Requires Linux, access to the TPM and default endorsement authorization.
/// Does not clear the TPM, persist keys or change hierarchy authorization.
#[derive(Parser)]
#[command(version)]
struct Cli {
    /// TPM connection, for example device:/dev/tpmrm0 or swtpm:host=127.0.0.1,port=2321.
    #[arg(long, default_value = "device:/dev/tpmrm0")]
    tcti: String,

    /// Seconds per TSS call, including connection setup and context cleanup.
    /// Allow time for hardware RSA key generation. A timeout ends the check without retrying.
    #[arg(long, default_value_t = 120, value_parser = clap::value_parser!(u32).range(1..))]
    command_timeout_secs: u32,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(&cli) {
        Ok(()) => {
            println!(
                "PASS  {}  AK Name verified, TPM2_ActivateCredential returned the original credential",
                cli.tcti
            );
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("FAIL  {}  {error:#}", cli.tcti);
            ExitCode::FAILURE
        }
    }
}

#[cfg(target_os = "linux")]
fn run(cli: &Cli) -> eyre::Result<()> {
    let connection = cli
        .tcti
        .parse()
        .map_err(|_| eyre::eyre!("invalid TCTI, see --help for examples"))?;
    let timeout = std::time::Duration::from_secs(cli.command_timeout_secs.into());
    verify::make_credential(connection, timeout)
}

#[cfg(not(target_os = "linux"))]
fn run(_cli: &Cli) -> eyre::Result<()> {
    eyre::bail!("TPM verification requires linux")
}
