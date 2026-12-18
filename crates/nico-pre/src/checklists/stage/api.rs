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

//! `stage.reach.api`: the host `nico-pre` runs on reaches the NICo API on its VIP.
//!
//! One `python3` program on this host connects to `serviceVips.api` on the external gRPC port of
//! the `nico-api` Service (443 unless `nico-api.externalService.port` in the Core values says
//! otherwise) and completes a TLS handshake, without verifying the certificate: the handshake
//! shows that a TLS service answers at the address, and the protocol it selects (`h2` offered) says
//! more about it; neither proves that the service is the NICo API. It needs Core deployed;
//! before it nothing holds the VIP. What the staging host sees is not what a DPU sees: that is
//! `ingest.mh-dpu-oob.api`.

use std::net::IpAddr;

use eyre::eyre;

use crate::checklists::fabric::frr;
use crate::collaterals;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// The external gRPC port of the `nico-api` chart (`externalService.port`).
const DEFAULT_PORT: u16 = 443;

/// The program: connect, then handshake. The host and the port are its arguments, parsed by the
/// caller, so nothing but an address and a number reaches the shell.
const PROGRAM: &str = "import socket, ssl, sys
host, port = sys.argv[1], int(sys.argv[2])
try:
    s = socket.create_connection((host, port), timeout=5)
except socket.timeout:
    print(\"connect=timed out\"); sys.exit(0)
except OSError as e:
    print(\"connect=\" + (e.strerror or str(e)).replace(\"\\n\", \" \")); sys.exit(0)
print(\"connect=ok\")
try:
    c = ssl.create_default_context()
    c.check_hostname = False
    c.verify_mode = ssl.CERT_NONE
    c.set_alpn_protocols([\"h2\"])
    w = c.wrap_socket(s)
    print(\"tls=ok\")
    print(\"alpn=\" + (w.selected_alpn_protocol() or \"none\"))
except Exception as e:
    print(\"tls=\" + str(e).replace(\"\\n\", \" \"))
";

/// Where the Core values state the external gRPC port of the `nico-api` Service.
const PORT_KEY: &str = "nico-api.externalService.port";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    // Core values that cannot be read leave the default port, said in the result; a port the
    // values state that is not a port number is an error, not a quiet 443. Only the values as a
    // tree are read: the embedded site TOML, which this check does not use, may be missing or
    // malformed without hiding a port the values state.
    let (port, note) = match collaterals::core_values_tree(ctx) {
        Ok(tree) => (external_port(&tree)?, String::new()),
        Err(_) => (
            DEFAULT_PORT,
            format!(
                "; the Core values could not be read, so the default port {DEFAULT_PORT} was used"
            ),
        ),
    };
    check(ctx.sd, port, &note, &probe::shared(), &Target::Local)
}

/// The external gRPC port the Core values state, or the chart's default when they state none.
fn external_port(values: &collaterals::Values) -> eyre::Result<u16> {
    if values.get(PORT_KEY).is_none() {
        return Ok(DEFAULT_PORT);
    }
    values
        .u64(PORT_KEY)
        .and_then(|p| u16::try_from(p).ok())
        .filter(|p| *p > 0)
        .ok_or_else(|| eyre!("`{PORT_KEY}` in {} is not a port number", values.name()))
}

fn script(vip: IpAddr, port: u16) -> String {
    format!(
        "echo '@@nico-pre:api@@'\npython3 - {vip} {port} <<'NICO_PY'\n{PROGRAM}NICO_PY\necho \"exit=$?\"\n"
    )
}

/// What the program printed.
#[derive(Debug, PartialEq)]
enum Reached {
    /// The handshake completed, with the protocol the server selected (`none` when it chose none).
    Tls(String),
    /// Connected, but no TLS handshake.
    NoTls(String),
    /// No connection, with the reason.
    NoConnection(String),
    /// `python3` is not installed.
    NoPython,
    Unreadable(String),
}

fn read(text: &str) -> Reached {
    let value = |key: &str| {
        text.lines()
            .find_map(|l| l.trim().strip_prefix(key))
            .map(str::to_string)
    };
    if text.contains("exit=127") {
        return Reached::NoPython;
    }
    match (value("connect="), value("tls=")) {
        (Some(c), _) if c != "ok" => Reached::NoConnection(c),
        (Some(_), Some(t)) if t == "ok" => {
            Reached::Tls(value("alpn=").unwrap_or_else(|| "none".to_string()))
        }
        (Some(_), Some(t)) => Reached::NoTls(t),
        _ => Reached::Unreadable(
            text.lines()
                .find(|l| !l.trim().is_empty() && !l.starts_with("exit="))
                .unwrap_or("no output")
                .trim()
                .to_string(),
        ),
    }
}

/// The check, run on `target`: this host in production, a stand-in `ssh` in the tests.
fn check(
    sd: &SiteDef,
    port: u16,
    note: &str,
    runner: &Runner,
    target: &Target,
) -> eyre::Result<Outcome> {
    let vip = sd.network.service_vips.api;
    let sections = frr::read(runner, target, &script(vip, port))
        .map_err(|e| eyre!("could not reach the NICo API from this host: {e}"))?;
    let at = format!("{vip}:{port}");
    match read(sections.get("api").unwrap_or_default()) {
        Reached::Tls(alpn) => Ok(Outcome::Pass(format!(
            "this host connects to {at}, where the API VIP is, and the service accepts a TLS \
             handshake (negotiated protocol {alpn}, certificate not verified){note}"
        ))),
        Reached::NoConnection(why) => Ok(Outcome::Fail {
            observed: format!("no connection to {at}, the API VIP, from this host: {why}{note}"),
            fix: "this host's route to the API VIP, a firewall on the port, the VIP being held \
                  by MetalLB, and that nico-api is deployed (`setup.sh` phase 6)"
                .to_string(),
        }),
        Reached::NoTls(why) => Ok(Outcome::Fail {
            observed: format!("connected to {at}, the API VIP, from this host but the TLS handshake failed: {why}{note}"),
            fix: "that the service on the VIP is nico-api, on its external gRPC port (`externalService.port`)"
                .to_string(),
        }),
        Reached::NoPython => Err(eyre!("`python3` is not installed on this host")),
        Reached::Unreadable(why) => Err(eyre!(
            "could not read the answer of the connection test from this host: {why}"
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    fn host(dir: &std::path::Path, out: &str) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:api@@'; cat <<'NICO_EOF'\n{out}\nNICO_EOF\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    fn target() -> Target {
        Target::Ssh("stage".to_string())
    }

    #[test]
    fn what_the_program_printed_is_read() {
        assert_eq!(
            read("connect=ok\ntls=ok\nalpn=h2\nexit=0\n"),
            Reached::Tls("h2".to_string())
        );
        assert_eq!(
            read("connect=ok\ntls=ok\nalpn=none\nexit=0\n"),
            Reached::Tls("none".to_string())
        );
        assert_eq!(
            read("connect=Connection refused\nexit=0\n"),
            Reached::NoConnection("Connection refused".to_string())
        );
        assert_eq!(
            read("connect=ok\ntls=EOF occurred in violation of protocol\n"),
            Reached::NoTls("EOF occurred in violation of protocol".to_string())
        );
        assert_eq!(
            read("sh: python3: not found\nexit=127\n"),
            Reached::NoPython
        );
        assert_eq!(
            read("nothing useful\nexit=1\n"),
            Reached::Unreadable("nothing useful".to_string())
        );
    }

    #[test]
    fn the_program_takes_the_address_and_the_port() {
        let text = script("10.10.126.208".parse().unwrap(), 8443);
        assert!(
            text.contains("python3 - 10.10.126.208 8443 <<'NICO_PY'"),
            "{text}"
        );
        assert!(text.contains("CERT_NONE"), "{text}");
        assert!(text.contains("selected_alpn_protocol"), "{text}");
    }

    /// A handshake that completes passes naming the address and the port; a refusal and a
    /// handshake that fails are failures that say which; no `python3` is an error.
    #[test]
    fn the_check_connects_and_handshakes_from_this_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, 443, "", &host(dir.path(), "connect=ok\ntls=ok\nalpn=h2\nexit=0"), &target()).unwrap();
            let Outcome::Pass(text) = &outcome else { panic!("{outcome:?}") };
            assert!(text.contains("10.10.126.208:443"), "{text}");
            assert!(text.contains("negotiated protocol h2"), "{text}");
            assert!(!text.contains("is the NICo API"), "{text}");

            let outcome = check(ctx.sd, 8443, "", &host(dir.path(), "connect=Connection refused\nexit=0"), &target()).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("no connection to 10.10.126.208:8443, the API VIP, from this host: Connection refused"), "{observed}");
            assert!(fix.contains("route"), "{fix}");

            let outcome = check(ctx.sd, 443, "", &host(dir.path(), "connect=ok\ntls=wrong version number\nexit=0"), &target()).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else { panic!("{outcome:?}") };
            assert!(observed.contains("TLS handshake failed: wrong version number"), "{observed}");

            let err = check(ctx.sd, 443, "", &host(dir.path(), "sh: python3: not found\nexit=127"), &target()).unwrap_err().to_string();
            assert!(err.contains("`python3` is not installed on this host"), "{err}");
        });
    }

    fn values(text: &str) -> collaterals::Values {
        collaterals::Values {
            path: std::path::PathBuf::from("nico-core.yaml"),
            root: serde_yaml::from_str(text).unwrap(),
        }
    }

    /// The port is the chart's default when the Core values state none, the stated one as a number
    /// or a string, and an error when the stated value is not a port number.
    #[test]
    fn the_port_comes_from_the_core_values_or_is_refused() {
        assert_eq!(external_port(&values("nico-api: {}")).unwrap(), 443);
        let stated = |v: &str| values(&format!("nico-api:\n  externalService:\n    port: {v}"));
        assert_eq!(external_port(&stated("8443")).unwrap(), 8443);
        assert_eq!(external_port(&stated("\"8443\"")).unwrap(), 8443);
        for bad in ["abc", "0", "70000", "\"\""] {
            let err = external_port(&stated(bad)).unwrap_err().to_string();
            assert!(
                err.contains(
                    "`nico-api.externalService.port` in nico-core.yaml is not a port number"
                ),
                "{bad}: {err}"
            );
        }
    }

    /// A port that could not be learnt is said in the result, whatever the verdict.
    #[test]
    fn a_default_port_used_for_lack_of_values_is_named() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let note = "; the Core values could not be read, so the default port 443 was used";
            let outcome = check(
                ctx.sd,
                443,
                note,
                &host(dir.path(), "connect=ok\ntls=ok\nalpn=h2\nexit=0"),
                &target(),
            )
            .unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(text.ends_with(note), "{text}");
            let outcome = check(
                ctx.sd,
                443,
                note,
                &host(dir.path(), "connect=Connection refused\nexit=0"),
                &target(),
            )
            .unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(observed.ends_with(note), "{observed}");
        });
    }
}
