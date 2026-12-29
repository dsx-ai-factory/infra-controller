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

//! `fabric.dpu.hostname`: each site controller, and each control-plane DPU the site definition
//! gives `dpuSsh` for, resolves its own hostname.
//!
//! `sudo` on a machine that cannot resolve its own hostname prints `sudo: unable to resolve host
//! <name>` and waits for the failed lookup before it runs the command, so every check that reads
//! the machine through `sudo` is slow, and a read of many commands runs out of time. The machine
//! is read over SSH: its hostname, whether `getent ahosts` finds it, and whether `sudo -n true`
//! prints the warning. The check comes first in the table so its reason stands before the
//! timeouts it explains.

use std::time::Duration;

use eyre::eyre;

use super::frr::{self, Sections};
use crate::harness::{Ctx, Outcome};
use crate::probe::{self, Runner, Target};
use crate::sitedef::SiteDef;

/// How long one machine may take: `sudo` waits for the failed lookup, which can be longer than the
/// default of one `ssh` command. A longer timeout of the runner is kept.
const DEADLINE: Duration = Duration::from_secs(60);

/// The machine's hostname, the lookup of it (`nogetent` when there is no `getent`, which is not
/// the lookup failing), the count of `sudo` warnings, and the status of `sudo -n true` with its
/// first line, each after its marker. `grep -c` prints 0 and exits 1 when there is no warning, so
/// the pipeline ends in `true`.
const SCRIPT: &str = "echo '@@nico-pre:hostname@@'\n\
    h=$(hostname)\n\
    echo \"$h\"\n\
    echo '@@nico-pre:resolve@@'\n\
    if ! command -v getent >/dev/null 2>&1; then echo nogetent\n\
    elif getent ahosts \"$h\" >/dev/null 2>&1; then echo yes; else echo no; fi\n\
    out=$(sudo -n true 2>&1); st=$?\n\
    echo '@@nico-pre:sudo@@'\n\
    printf '%s\\n' \"$out\" | grep -c 'unable to resolve host'\n\
    echo '@@nico-pre:sudostatus@@'\n\
    echo \"$st\"\n\
    printf '%s\\n' \"$out\" | grep -v 'unable to resolve host' | head -n 1\n\
    true\n";

pub(super) fn run(ctx: &Ctx) -> eyre::Result<Outcome> {
    let control_plane_dpu = !ctx.decided("dpu-in-the-site-controllers", "no DPU");
    check(ctx.sd, control_plane_dpu, &probe::shared())
}

/// What one machine said about its hostname.
#[derive(Debug, PartialEq)]
struct Reading {
    hostname: String,
    resolves: bool,
    sudo_warns: bool,
    /// Why `sudo -n true` failed, when it did (it wants a password, or is not installed): a read
    /// that could not be made, which does not hide what the lookup showed.
    sudo_failure: Option<String>,
}

fn parse(text: &Sections) -> Result<Reading, String> {
    let hostname = text.get("hostname").unwrap_or_default().trim().to_string();
    if hostname.is_empty() {
        return Err("it printed no hostname".to_string());
    }
    let resolves = match text.get("resolve").unwrap_or_default().trim() {
        "yes" => true,
        "no" => false,
        // The tool is missing: neither the hostname nor the resolver is at fault.
        "nogetent" => return Err("`getent` is not installed there".to_string()),
        other => return Err(format!("the lookup of its hostname printed `{other}`")),
    };
    let sudo_warns = text
        .get("sudo")
        .unwrap_or_default()
        .trim()
        .parse::<u32>()
        .map_err(|_| "the `sudo` probe printed no count".to_string())?
        > 0;
    // `sudo -n true` succeeds with the warning; any other failure (it wants a password, or
    // is not installed) is not a hostname finding, and the machine is not passed.
    let status = text.get("sudostatus").unwrap_or_default();
    let mut lines = status.lines().map(str::trim).filter(|l| !l.is_empty());
    let code: i32 = lines
        .next()
        .and_then(|l| l.parse().ok())
        .ok_or_else(|| "the `sudo` probe printed no status".to_string())?;
    let sudo_failure = (code != 0).then(|| {
        format!(
            "`sudo -n true` failed with status {code}: {}",
            lines.next().unwrap_or("no message")
        )
    });
    Ok(Reading {
        hostname,
        resolves,
        sudo_warns,
        sudo_failure,
    })
}

/// What is wrong with the machine's hostname, or nothing.
fn problem(r: &Reading) -> Option<String> {
    let mut parts = Vec::new();
    if !r.resolves {
        parts.push(format!(
            "its hostname `{}` does not resolve (`getent ahosts` finds nothing)",
            r.hostname
        ));
    }
    if r.sudo_warns {
        // The hostname is named once: by the first part when that is there, else here.
        let who = if r.resolves {
            format!("its hostname `{}`: ", r.hostname)
        } else {
            String::new()
        };
        parts.push(format!(
            "{who}`sudo` prints \"unable to resolve host\" and waits for the lookup before it runs"
        ));
    }
    // One finding: the report splits a result at a semicolon, and the second part alone would
    // lose the machine it is about.
    (!parts.is_empty()).then(|| parts.join(", and "))
}

/// The machines to read: each site controller over SSH to its `hostName`, and its DPU over
/// `dpuSsh` when the site has control-plane DPUs. The DPUs without `dpuSsh` are named for the
/// result.
fn machines(sd: &SiteDef, control_plane_dpu: bool) -> (Vec<(String, Target)>, Vec<String>) {
    let mut out: Vec<(String, Target)> = sd
        .hosts
        .site_controllers
        .iter()
        .map(|sc| (sc.host_name.clone(), Target::Ssh(sc.host_name.clone())))
        .collect();
    let mut deferred = Vec::new();
    if control_plane_dpu {
        let dpus = frr::dpus(sd);
        out.extend(
            dpus.read
                .into_iter()
                .map(|d| (format!("the DPU of {}", d.controller.host_name), d.target)),
        );
        deferred = dpus.deferred;
    }
    (out, deferred)
}

fn check(sd: &SiteDef, control_plane_dpu: bool, runner: &Runner) -> eyre::Result<Outcome> {
    let runner = runner.clone().with_timeout(runner.timeout().max(DEADLINE));
    let (machines, deferred) = machines(sd, control_plane_dpu);
    let (mut fails, mut unreached, mut held) = (Vec::new(), Vec::new(), Vec::new());
    for (label, target) in &machines {
        match frr::read(&runner, target, SCRIPT).and_then(|s| parse(&s)) {
            Err(e) => unreached.push(format!("{label}: {e}")),
            Ok(r) => match (&r.sudo_failure, problem(&r)) {
                // A hostname that does not resolve is confirmed whatever `sudo` did: the failure of
                // `sudo` is said beside it, and the resolver fix stands.
                (Some(f), Some(p)) => fails.push(format!("{label}: {p}, and {f}")),
                // The hostname resolves but `sudo` could not run: a read that could not be made.
                (Some(f), None) => unreached.push(format!("{label}: {f}")),
                (None, Some(p)) => fails.push(format!("{label}: {p}")),
                (None, None) => held.push(format!("{label} ({})", r.hostname)),
            },
        }
    }
    let note = frr::deferred_note(&deferred);
    if !fails.is_empty() {
        return Ok(Outcome::Fail {
            observed: format!("{}{note}", fails.join("; ")),
            fix: "on each machine named, add its hostname to `/etc/hosts` (for example \
                  `127.0.1.1 <hostname>`), or make the resolver there answer for it"
                .to_string(),
        });
    }
    if !unreached.is_empty() {
        return Err(eyre!(
            "could not read the hostname of {}",
            unreached.join("; ")
        ));
    }
    Ok(Outcome::Pass(format!(
        "{} machines resolve their own hostname: {}{note}",
        held.len(),
        held.join(", ")
    )))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::Example;

    /// A stand-in `ssh` for every machine: it prints the sections the real script prints.
    fn site(dir: &std::path::Path, hostname: &str, resolves: &str, warnings: &str) -> Runner {
        site_with_status(dir, hostname, resolves, warnings, "0")
    }

    /// `site`, with `sudo -n true` ending with `status` (a status and, after a line break, its
    /// message).
    fn site_with_status(
        dir: &std::path::Path,
        hostname: &str,
        resolves: &str,
        warnings: &str,
        status: &str,
    ) -> Runner {
        let path = dir.join("ssh");
        probe::write_script(
            &path,
            &format!(
                "echo '@@nico-pre:hostname@@'; echo '{hostname}'\n\
                 echo '@@nico-pre:resolve@@'; echo '{resolves}'\n\
                 echo '@@nico-pre:sudo@@'; echo '{warnings}'\n\
                 echo '@@nico-pre:sudostatus@@'; printf '%s\\n' '{status}'\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2"
            ),
        );
        Runner::default().with_ssh_program(path)
    }

    fn sections(hostname: &str, resolve: &str, sudo: &str) -> Sections {
        sections_with_status(hostname, resolve, sudo, "0")
    }

    fn sections_with_status(hostname: &str, resolve: &str, sudo: &str, status: &str) -> Sections {
        Sections::parse(&format!(
            "@@nico-pre:hostname@@\n{hostname}\n@@nico-pre:resolve@@\n{resolve}\n@@nico-pre:sudo@@\n{sudo}\n@@nico-pre:sudostatus@@\n{status}\n"
        ))
    }

    /// What the machine printed is read as it is, and a half answer is an error, not a pass.
    #[test]
    fn a_reading_is_parsed_and_a_half_answer_is_refused() {
        assert_eq!(
            parse(&sections("dpu1", "yes", "0")),
            Ok(Reading {
                hostname: "dpu1".to_string(),
                resolves: true,
                sudo_warns: false,
                sudo_failure: None,
            })
        );
        assert_eq!(
            parse(&sections("dpu1", "no", "2")),
            Ok(Reading {
                hostname: "dpu1".to_string(),
                resolves: false,
                sudo_warns: true,
                sudo_failure: None,
            })
        );
        assert!(
            parse(&sections("", "yes", "0"))
                .unwrap_err()
                .contains("no hostname")
        );
        assert!(
            parse(&sections("dpu1", "maybe", "0"))
                .unwrap_err()
                .contains("`maybe`")
        );
        assert!(
            parse(&sections("dpu1", "yes", "x"))
                .unwrap_err()
                .contains("no count")
        );
        // A missing `getent` is not a lookup that failed, and a `sudo` that fails for another
        // reason is not a pass.
        assert!(
            parse(&sections("dpu1", "nogetent", "0"))
                .unwrap_err()
                .contains("`getent` is not installed")
        );
        let failed = parse(&sections_with_status(
            "dpu1",
            "yes",
            "0",
            "1\nsudo: a password is required",
        ))
        .unwrap();
        assert_eq!(
            failed.sudo_failure.as_deref(),
            Some("`sudo -n true` failed with status 1: sudo: a password is required")
        );
        assert!(
            parse(&Sections::parse(
                "@@nico-pre:hostname@@\ndpu1\n@@nico-pre:resolve@@\nyes\n@@nico-pre:sudo@@\n0\n"
            ))
            .unwrap_err()
            .contains("no status")
        );
    }

    /// Each way a hostname fails is named, and a machine with neither is clean.
    #[test]
    fn what_is_wrong_is_named() {
        let reading = |resolves, sudo_warns| Reading {
            hostname: "dpu1".to_string(),
            resolves,
            sudo_warns,
            sudo_failure: None,
        };
        assert_eq!(problem(&reading(true, false)), None);
        let both = problem(&reading(false, true)).unwrap();
        assert!(
            both.contains("`dpu1` does not resolve") && both.contains("unable to resolve host")
        );
        // One finding with no semicolon, which the report would split from the machine's name.
        assert!(!both.contains("; "), "{both}");
        assert!(both.contains(", and `sudo` prints"), "{both}");
        assert!(
            problem(&reading(false, false))
                .unwrap()
                .contains("does not resolve")
        );
        let sudo = problem(&reading(true, true)).unwrap();
        assert!(sudo.contains("unable to resolve host") && !sudo.contains("does not resolve"));
        // The machine is named by its hostname even when only `sudo` complains.
        assert!(sudo.contains("`dpu1`"), "{sudo}");
    }

    /// The whole check over a stand-in `ssh`: every machine that resolves passes, naming the
    /// controllers and their DPUs; one that does not is a failure naming its hostname and the
    /// fix; the `sudo` warning alone fails; a machine that prints nothing usable is an error.
    #[test]
    fn the_check_reads_every_controller_and_its_dpu() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), "m1", "yes", "0")).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("6 machines resolve their own hostname: sc1 (m1), sc2 (m1), sc3 (m1), the DPU of sc1 (m1)"),
                "{text}"
            );

            let outcome = check(ctx.sd, true, &site(dir.path(), "m1", "no", "3")).unwrap();
            let Outcome::Fail { observed, fix } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: its hostname `m1` does not resolve")
                    && observed.contains("the DPU of sc3: its hostname `m1` does not resolve"),
                "{observed}"
            );
            assert!(fix.contains("/etc/hosts"), "{fix}");

            let outcome = check(ctx.sd, true, &site(dir.path(), "m1", "yes", "1")).unwrap();
            let Outcome::Fail { observed, .. } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: its hostname `m1`: `sudo` prints \"unable to resolve host\"")
                    && !observed.contains("does not resolve"),
                "{observed}"
            );

            // The lookup is confirmed to fail and `sudo` also needs a password: both are said, with
            // the resolver fix. If the hostname resolves, the failed `sudo` is a read error.
            let outcome = check(
                ctx.sd,
                false,
                &site_with_status(dir.path(), "m1", "no", "0", "1\nsudo: a password is required"),
            )
            .unwrap();
            let Outcome::Fail { observed, fix } = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                observed.contains("sc1: its hostname `m1` does not resolve")
                    && observed.contains("and `sudo -n true` failed with status 1"),
                "{observed}"
            );
            assert!(fix.contains("/etc/hosts"), "{fix}");
            let err = check(
                ctx.sd,
                false,
                &site_with_status(dir.path(), "m1", "yes", "0", "1\nsudo: a password is required"),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err.contains("sc1: `sudo -n true` failed with status 1: sudo: a password is required"),
                "{err}"
            );

            // A machine with no `getent` is a read that could not be made, not a hostname that does
            // not resolve: an error that says which tool is missing, and no `/etc/hosts` advice.
            let outcome = check(ctx.sd, true, &site(dir.path(), "m1", "nogetent", "0"));
            let err = outcome.unwrap_err().to_string();
            assert!(
                err.contains("sc1: `getent` is not installed there"),
                "{err}"
            );

            let broken = dir.path().join("broken");
            std::fs::create_dir(&broken).unwrap();
            let err = check(ctx.sd, true, &site(&broken, "", "yes", "0"))
                .unwrap_err()
                .to_string();
            assert!(err.contains("sc1: it printed no hostname"), "{err}");
        });
    }

    /// With no DPU only the controllers are read; a DPU without `dpuSsh` is named, not read.
    #[test]
    fn a_site_without_dpus_reads_the_controllers_only() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, false, &site(dir.path(), "m1", "yes", "0")).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("3 machines resolve their own hostname: sc1 (m1)"),
                "{text}"
            );
            assert!(!text.contains("the DPU of"), "{text}");
        });
        let example = Example::new();
        example.splice(
            "site-def.yaml",
            "dpuSsh: { address: 10.10.248.56, user: ubuntu },",
            "",
        );
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let outcome = check(ctx.sd, true, &site(dir.path(), "m1", "yes", "0")).unwrap();
            let Outcome::Pass(text) = &outcome else {
                panic!("{outcome:?}")
            };
            assert!(
                text.starts_with("5 machines")
                    && text.ends_with("; deferred: the DPU of sc2 (no dpuSsh)"),
                "{text}"
            );
        });
    }

    /// A machine that is slow to answer, as one whose `sudo` waits for a failed lookup is, is read
    /// to the end under a runner whose own timeout is shorter than the wait.
    #[test]
    fn a_slow_machine_is_given_the_time_sudo_needs() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("ssh");
            probe::write_script(
                &path,
                "sleep 1\n\
                 echo '@@nico-pre:hostname@@'; echo m1\n\
                 echo '@@nico-pre:resolve@@'; echo yes\n\
                 echo '@@nico-pre:sudo@@'; echo 0\n\
                 echo '@@nico-pre:sudostatus@@'; echo 0\n\
                 printf '\\n@nico-pre-exit=0@\\n' >&2",
            );
            let short = Runner::default()
                .with_ssh_program(path)
                .with_timeout(Duration::from_millis(500));
            let outcome = check(ctx.sd, false, &short).unwrap();
            assert!(matches!(outcome, Outcome::Pass(_)), "{outcome:?}");
        });
    }
}
