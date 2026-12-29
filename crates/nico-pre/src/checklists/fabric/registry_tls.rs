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

//! `fabric.registry.tls`: the registry the DPUs pull from answers over TLS from a site controller.
//!
//! With DPF every DPU pulls images and charts from `hosts.registryHost`. The check asks from the
//! first site controller; that a DPU's network reaches it is an `ingest` check. One `curl` asks for `/v2/`
//! with the CA of `caSource` (or the site controller's own bundle when none is stated); the CA is sent
//! on stdin and written to a temporary file there that the script removes. When the TLS
//! verification fails, a second `curl` that does not verify reads who the registry presented
//! itself as, so the failure names the issuer.

use std::path::Path;
use std::time::Duration;

use eyre::{bail, eyre};

use super::curl::{curl_message, exit_status};
use super::vantage::vantages;
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner};

/// Seconds `curl` waits to connect, and at most for the whole request.
const CONNECT: &str = "5";
const MAX_TIME: &str = "20";
/// How long the runner lets the site controller take: both requests and some margin.
const RUNNER_TIMEOUT: Duration = Duration::from_secs(90);

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    if !ctx.decided("dpf", "Install") {
        return Ok(Outcome::Skip(
            "the `dpf` decision is not Install: no DPU pulls images across the DPU network"
                .to_string(),
        ));
    }
    let Some(registry) = ctx.sd.hosts.registry_host.as_ref() else {
        return Ok(Outcome::Skip("no hosts.registryHost stated".to_string()));
    };
    let ca = registry
        .ca_source
        .as_deref()
        .map(|source| read_ca(ctx, source))
        .transpose()?;
    check(
        ctx.sd,
        &registry.url,
        ca.as_deref(),
        &probe::shared().with_timeout(RUNNER_TIMEOUT),
    )
}

/// The CA a `file:` source names, read from the path against the site definition's directory.
fn read_ca(ctx: &Ctx, source: &str) -> eyre::Result<Vec<u8>> {
    let Some(path) = source.strip_prefix("file:") else {
        bail!("hosts.registryHost.caSource `{source}` is not a `file:` source");
    };
    let path = ctx.resolve(Path::new(path));
    let ca = std::fs::read(&path)
        .map_err(|e| eyre!("cannot read the registry CA {}: {e}", path.display()))?;
    if !String::from_utf8_lossy(&ca).contains("-----BEGIN CERTIFICATE-----") {
        bail!("{} holds no PEM certificate", path.display());
    }
    Ok(ca)
}

/// The `host[:port]` of a registry URL given with or without `https://`; `None` for `http://`,
/// where there is no TLS to test. It ends up inside a quoted shell word, so only what a host
/// name, an address and a port are made of is accepted.
fn authority(url: &str) -> eyre::Result<Option<String>> {
    let (scheme, rest) = url.split_once("://").unwrap_or(("https", url));
    if scheme.eq_ignore_ascii_case("http") {
        return Ok(None);
    }
    if !scheme.eq_ignore_ascii_case("https") {
        bail!("hosts.registryHost.url `{url}` has the scheme `{scheme}`, not https");
    }
    let authority = rest.split('/').next().unwrap_or_default();
    let plain =
        |c: char| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_' | ':' | '[' | ']');
    if authority.is_empty() || !authority.chars().all(plain) {
        bail!("hosts.registryHost.url `{url}` is not a host name or address with an optional port");
    }
    Ok(Some(authority.to_string()))
}

/// What the site controller runs. With a CA it arrives on stdin and goes to a temporary file that is
/// removed on the way out, whatever `curl` does.
fn script(authority: &str, with_ca: bool) -> String {
    let url = format!("https://{authority}/v2/");
    let (setup, cacert) = if with_ca {
        (
            "c=$(mktemp) || exit 1\ntrap 'rm -f \"$c\"' EXIT\ncat > \"$c\"\n",
            " --cacert \"$c\"",
        )
    } else {
        ("", "")
    };
    format!(
        "{setup}echo '@@verify'\n\
         curl -q -sS --noproxy '*' -o /dev/null --connect-timeout {CONNECT} --max-time {MAX_TIME}{cacert} -w 'code=%{{http_code}}\\n' '{url}' 2>&1\n\
         s=$?; echo \"status=$s\"\n\
         if [ \"$s\" -ne 0 ]; then echo '@@peer'; curl -q -ksSv --noproxy '*' -o /dev/null --connect-timeout {CONNECT} --max-time {MAX_TIME} '{url}' 2>&1 | grep -E 'subject:|issuer:'; fi\n\
         exit 0\n"
    )
}

/// What the verifying `curl` said.
#[derive(Debug, PartialEq)]
struct Verify {
    status: i32,
    code: Option<u16>,
    message: Option<String>,
}

/// The certificate the registry presented, when `curl` could read it.
#[derive(Debug, Default, PartialEq)]
struct Peer {
    subject: Option<String>,
    issuer: Option<String>,
}

fn sections(text: &str) -> (Verify, Peer) {
    let mut verify = String::new();
    let mut peer = Peer::default();
    let mut in_peer = false;
    for line in text.lines() {
        match line {
            "@@verify" => in_peer = false,
            "@@peer" => in_peer = true,
            _ if in_peer => {
                let field = |name: &str| line.split_once(name).map(|(_, v)| v.trim().to_string());
                if peer.subject.is_none() {
                    peer.subject = field("subject:");
                }
                if peer.issuer.is_none() {
                    peer.issuer = field("issuer:");
                }
            }
            _ => {
                verify.push_str(line);
                verify.push('\n');
            }
        }
    }
    let code = verify
        .lines()
        .find_map(|l| l.strip_prefix("code="))
        .and_then(|c| c.trim().parse().ok())
        .filter(|c| *c != 0);
    (
        Verify {
            status: exit_status(&verify),
            code,
            message: curl_message(&verify),
        },
        peer,
    )
}

/// The verdict on what the site controller reported. `via` names the site controller and `trust` what it
/// verified against.
fn judge(
    authority: &str,
    via: &str,
    trust: &str,
    verify: &Verify,
    peer: &Peer,
) -> eyre::Result<Outcome> {
    let message = verify
        .message
        .as_deref()
        .map_or(String::new(), |m| format!(" {m}"));
    let fail = |observed: String, fix: &str| {
        Ok(Outcome::Fail {
            observed,
            fix: fix.to_string(),
        })
    };
    match verify.status {
        0 => match verify.code {
            Some(200 | 401) => Ok(Outcome::Pass(format!(
                "{authority} from {via}: TLS ok, /v2/ answered {}",
                verify.code.unwrap_or_default()
            ))),
            Some(code) => Ok(Outcome::Warn {
                observed: format!("{authority} from {via}: TLS ok, but /v2/ answered {code}"),
                fix: "a registry answers /v2/ with 200 or 401; check that the name reaches the \
                      registry and not another service"
                    .to_string(),
            }),
            None => Err(eyre!(
                "{authority} from {via}: curl succeeded without an HTTP status"
            )),
        },
        127 => Err(eyre!("{via}: `curl` is not installed there")),
        6 => fail(
            format!("{authority} from {via}: the name does not resolve{message}"),
            "the DNS the DPU network uses must resolve the registry name (`fabric.dns.resolution`)",
        ),
        7 | 28 => fail(
            format!(
                "{authority} from {via}: no connection (refused, no route or timed out){message}"
            ),
            "the route or a firewall between the DPU network and the registry, or the registry's port",
        ),
        35 => fail(
            format!("{authority} from {via}: the TLS handshake failed{message}"),
            "the registry port speaks TLS, and its protocol versions and ciphers are ones the DPU's curl offers",
        ),
        77 => fail(
            format!("{authority} from {via}: the CA file from caSource was not usable{message}"),
            "`caSource` must name a PEM file with the CA certificate",
        ),
        51 | 58 | 59 | 60 | 82 | 83 | 90 | 91 => {
            let presented = match (&peer.subject, &peer.issuer) {
                (Some(s), Some(i)) => format!("; it presented {s}, issued by {i}"),
                _ => String::new(),
            };
            fail(
                format!(
                    "{authority} from {via}: the certificate is not trusted with {trust}{message}{presented}"
                ),
                "`caSource` must be the CA that issued the registry certificate, and the \
                 certificate must carry the registry name",
            )
        }
        n => fail(
            format!("{authority} from {via}: curl exit {n}{message}"),
            "see curl's message",
        ),
    }
}

fn check(
    sd: &crate::sitedef::SiteDef,
    url: &str,
    ca: Option<&[u8]>,
    runner: &Runner,
) -> eyre::Result<Outcome> {
    let Some(authority) = authority(url)? else {
        return Ok(Outcome::Skip(format!(
            "hosts.registryHost.url `{url}` is http: there is no TLS to test"
        )));
    };
    let (vantages, _) = vantages(sd);
    let Some(vantage) = vantages.into_iter().next() else {
        return Ok(Outcome::Skip("no site controller is stated".to_string()));
    };
    let script = script(&authority, ca.is_some());
    let out = runner
        .run(&vantage.target, &["sh", "-c", &script], ca)
        .map_err(|e| eyre!("could not test the registry from {}: {e}", vantage.name))?;
    if out.status == 127 {
        return Err(eyre!("{}: `sh` is not installed there", vantage.name));
    }
    let (verify, peer) = sections(&out.stdout_text());
    let trust = if ca.is_some() {
        "the CA in caSource"
    } else {
        "the site controller's own CA bundle (no caSource)"
    };
    judge(&authority, &vantage.name, trust, &verify, &peer)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;
    use crate::probe::Target;

    /// What `curl` 8.14 printed against a local TLS server with a throwaway CA (captured in a
    /// container): trusted answers 401 and 404, an untrusted CA, no CA stated, a certificate for
    /// another name, a refused connection, a name that does not resolve, and a port without TLS.
    const REAL: &str = include_str!("fixtures/curl-registry-tls-linux.txt");

    fn real(section: &str) -> String {
        REAL.split("== ")
            .find(|s| s.starts_with(section))
            .and_then(|b| b.split_once('\n'))
            .map(|(_, rest)| rest.to_string())
            .unwrap_or_else(|| panic!("no `{section}` in the fixture"))
    }

    fn judged(section: &str) -> Outcome {
        let (verify, peer) = sections(&real(section));
        judge(
            "registry.test:8443",
            "site controller sc1",
            "the CA in caSource",
            &verify,
            &peer,
        )
        .unwrap()
    }

    /// Each real transfer, and what the operator is told.
    #[test]
    fn real_curl_output_is_read_and_judged() {
        let Outcome::Pass(text) = judged("trusted 401") else {
            panic!()
        };
        assert_eq!(
            text,
            "registry.test:8443 from site controller sc1: TLS ok, /v2/ answered 401"
        );
        let Outcome::Warn { observed, .. } = judged("trusted 404") else {
            panic!()
        };
        assert!(
            observed.ends_with("TLS ok, but /v2/ answered 404"),
            "{observed}"
        );

        // A CA that did not issue the certificate, and no CA stated: both name the issuer.
        for section in ["wrong ca", "no ca"] {
            let Outcome::Fail { observed, .. } = judged(section) else {
                panic!()
            };
            assert!(
                observed.contains("not trusted with the CA in caSource")
                    && observed.contains("unable to get local issuer certificate")
                    && observed
                        .contains("it presented CN=registry.test, issued by CN=Test Registry CA"),
                "{observed}"
            );
        }
        let Outcome::Fail { observed, .. } = judged("wrong name") else {
            panic!()
        };
        assert!(
            observed.contains(
                "no alternative certificate subject name matches target hostname 'localhost'"
            ),
            "{observed}"
        );
        let Outcome::Fail { observed, .. } = judged("refused") else {
            panic!()
        };
        assert!(
            observed.contains("no connection (refused, no route or timed out)"),
            "{observed}"
        );
        let Outcome::Fail { observed, .. } = judged("no such name") else {
            panic!()
        };
        assert!(observed.contains("the name does not resolve"), "{observed}");
        let Outcome::Fail { observed, .. } = judged("not tls") else {
            panic!()
        };
        assert!(observed.contains("the TLS handshake failed"), "{observed}");
    }

    /// The registry URL as an operator writes it: a bare name, a name with a port, with the
    /// scheme and a path, an address, an IPv6 address; `http` has no TLS; what a shell word
    /// cannot carry, and another scheme, are refused.
    #[test]
    fn the_registry_url_gives_the_host_and_port() {
        for (url, want) in [
            (
                "registry.site1.dc1.example.net",
                "registry.site1.dc1.example.net",
            ),
            ("registry.site1:5000", "registry.site1:5000"),
            ("https://registry.site1/v2/", "registry.site1"),
            ("10.10.250.30:443", "10.10.250.30:443"),
            ("[fd00::30]:5000", "[fd00::30]:5000"),
        ] {
            assert_eq!(authority(url).unwrap().as_deref(), Some(want), "{url}");
        }
        assert_eq!(authority("http://registry.site1").unwrap(), None);
        for bad in [
            "registry'; reboot; '",
            "",
            "ftp://registry",
            "reg istry",
            "https:///v2/",
        ] {
            assert!(authority(bad).is_err(), "{bad}");
        }
    }

    /// With a CA the script has `curl` use a temporary copy that is removed on the way out;
    /// without one it uses the host's bundle. Both read who the registry is only after a failure.
    #[test]
    fn the_script_carries_the_ca_and_cleans_up() {
        let with = script("registry.site1:5000", true);
        assert!(
            with.starts_with("c=$(mktemp) || exit 1\ntrap 'rm -f \"$c\"' EXIT\ncat > \"$c\"\n"),
            "{with}"
        );
        assert!(with.contains("--connect-timeout 5 --max-time 20 --cacert \"$c\" -w 'code=%{http_code}\\n' 'https://registry.site1:5000/v2/'"), "{with}");
        assert!(
            with.contains("if [ \"$s\" -ne 0 ]; then echo '@@peer'; curl -q -ksSv --noproxy '*'"),
            "{with}"
        );
        let without = script("registry.site1", false);
        assert!(
            !without.contains("--cacert") && !without.contains("mktemp"),
            "{without}"
        );
    }

    /// The script, run here with a `curl` that records what it is given: the CA sent on stdin
    /// is what `--cacert` names, and the temporary file is gone afterwards.
    #[test]
    fn the_ca_reaches_curl_on_stdin_and_is_removed() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        std::fs::create_dir(&bin).unwrap();
        let seen = dir.path().join("seen");
        let body = format!(
            "while [ $# -gt 0 ]; do if [ \"$1\" = --cacert ]; then cp \"$2\" '{seen}.ca'; echo \"$2\" > '{seen}.path'; fi; shift; done\n\
             echo 'code=200'",
            seen = seen.display()
        );
        probe::write_script(&bin.join("curl"), &body);
        let path = format!("{}:/usr/bin:/bin", bin.display());
        let runner = Runner::default().with_env("PATH", &path);
        let ca = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
        let out = runner
            .run(
                &Target::Local,
                &["sh", "-c", &script("registry.site1", true)],
                Some(ca),
            )
            .unwrap();
        let (verify, _) = sections(&out.stdout_text());
        assert_eq!(
            (verify.status, verify.code),
            (0, Some(200)),
            "{}",
            out.stdout_text()
        );
        assert_eq!(std::fs::read(format!("{}.ca", seen.display())).unwrap(), ca);
        let tmp = std::fs::read_to_string(format!("{}.path", seen.display())).unwrap();
        assert!(!Path::new(tmp.trim()).exists(), "{tmp} was left behind");
    }

    fn probe_host(dir: &Path, output: &str) -> Runner {
        let path = dir.join("ssh");
        let body =
            format!("cat <<'NICO_EOF'\n{output}\nNICO_EOF\nprintf '\\n@nico-pre-exit=0@\\n' >&2");
        probe::write_script(&path, &body);
        Runner::default().with_ssh_program(path)
    }

    /// A section of the fixture as a site controller prints it (it starts with `@@verify`).
    fn reported(section: &str) -> String {
        real(section)
    }

    /// The whole check over the example: the registry answers from the site controller only
    /// (not the BMC one); a failure names the site controller; and the inputs that leave nothing to
    /// test are skips, a missing or unreadable CA an error.
    #[test]
    fn the_check_runs_from_the_admin_probe_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let ca = b"-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n";
            let url = "registry.site1.dc1.example.net";
            let outcome = check(
                ctx.sd,
                url,
                Some(ca),
                &probe_host(dir.path(), &reported("trusted 401")),
            )
            .unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert_eq!(
                text,
                "registry.site1.dc1.example.net from site controller sc1: TLS ok, /v2/ answered 401"
            );
            let outcome = check(
                ctx.sd,
                url,
                None,
                &probe_host(dir.path(), &reported("no ca")),
            )
            .unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed
                    .contains("not trusted with the site controller's own CA bundle (no caSource)"),
                "{observed}"
            );

            let outcome = check(ctx.sd, "http://registry.site1", None, &Runner::default()).unwrap();
            assert!(
                matches!(&outcome, Outcome::Skip(w) if w.contains("no TLS to test")),
                "{outcome:?}"
            );
            let missing = probe_host(dir.path(), "@@verify\nsh: curl: not found\nstatus=127\n");
            let err = check(ctx.sd, url, None, &missing).unwrap_err().to_string();
            assert!(err.contains("`curl` is not installed there"), "{err}");
        });

        // The CA the site definition names must be a PEM file there.
        let example = Example::new();
        example.with_ctx(|ctx| {
            let err = read_ca(ctx, "file:./certs/registry-ca.pem")
                .unwrap_err()
                .to_string();
            assert!(err.contains("cannot read the registry CA"), "{err}");
            let err = read_ca(ctx, "env:REGISTRY_CA").unwrap_err().to_string();
            assert!(err.contains("is not a `file:` source"), "{err}");
        });
        let example = Example::new();
        std::fs::create_dir_all(example.path("certs")).unwrap();
        std::fs::write(example.path("certs/registry-ca.pem"), "not a certificate").unwrap();
        example.with_ctx(|ctx| {
            let err = read_ca(ctx, "file:./certs/registry-ca.pem")
                .unwrap_err()
                .to_string();
            assert!(err.contains("holds no PEM certificate"), "{err}");
        });
        std::fs::write(
            example.path("certs/registry-ca.pem"),
            "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n",
        )
        .unwrap();
        example.with_ctx(|ctx| {
            assert!(read_ca(ctx, "file:./certs/registry-ca.pem").is_ok());
            // The whole of `run`, over a stand-in `ssh`.
            let dir = tempfile::tempdir().unwrap();
            let outcome =
                probe::with_test_runner(probe_host(dir.path(), &reported("trusted 401")), || {
                    run(ctx).unwrap()
                });
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
        });

        // `dpf` pinned to Skip: nothing pulls through the DPU network.
        let example = Example::new();
        example.splice("site-def.yaml", "  # dpf: Install", "  dpf: Skip");
        let outcome = example.run(run);
        assert!(
            matches!(&outcome, Outcome::Skip(w) if w.contains("`dpf` decision is not Install")),
            "{outcome:?}"
        );
    }
}
