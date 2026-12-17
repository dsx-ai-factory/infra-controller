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

//! The probe hosts the segment-wide fabric checks run from: the admin probe host, which stands for
//! the admin segment and, with DPF, for the DPU network, and the BMC probe host.

use std::net::IpAddr;

use eyre::eyre;

use crate::derived_values;
use crate::probe::Target;
use crate::sitedef::SiteDef;

pub(super) struct Vantage {
    pub(super) name: String,
    pub(super) target: Target,
    /// The admin probe host: the checks that are about the DPU network run only from it.
    pub(super) admin: bool,
}

/// The vantage points the site definition states, and what the others lack. With a `--scope` the
/// admin segment is probed from this host (the staging host, or the site controller the tool runs
/// on), and with `pre-dpu` the BMC segment is left out.
pub(super) fn probe_hosts(sd: &SiteDef) -> (Vec<Vantage>, Vec<&'static str>) {
    let mut out = Vec::new();
    let mut deferred = Vec::new();
    let scope = super::scope();
    if let Some(scope) = scope {
        out.push(Vantage {
            name: match scope {
                super::Scope::Services => "this host (the staging host)".to_string(),
                super::Scope::PreDpu => "this host (the site controller)".to_string(),
            },
            target: Target::Local,
            admin: true,
        });
    } else {
        match sd.hosts.probe_hosts.as_ref().and_then(|p| p.admin) {
            Some(a) => out.push(Vantage {
                name: format!("probeHosts.admin {a}"),
                target: Target::Ssh(a.to_string()),
                admin: true,
            }),
            None => deferred.push("the admin segment (no hosts.probeHosts.admin)"),
        }
    }
    if scope == Some(super::Scope::PreDpu) {
        deferred.push("the BMC segment (outside --scope pre-dpu)");
        return (out, deferred);
    }
    match sd.hosts.bmc_probe_host {
        Some(a) => out.push(Vantage {
            name: format!("hosts.bmcProbeHost {a}"),
            target: Target::Ssh(a.to_string()),
            admin: false,
        }),
        None => deferred.push("the BMC segment (no hosts.bmcProbeHost)"),
    }
    (out, deferred)
}

/// The next hop the plan states for the replies and the default route of the site controller
/// `host`, and what it is: the DPU end of its control-plane /31, or with no DPU the admin
/// segment's gateway.
pub(super) fn expected_next_hop(
    sd: &SiteDef,
    derived: &derived_values::Derived,
    host: &str,
    control_plane_dpu: bool,
) -> eyre::Result<(IpAddr, &'static str)> {
    if !control_plane_dpu {
        return Ok((
            sd.network.segments.admin.gateway,
            "the admin segment's gateway",
        ));
    }
    let dpu_end = derived
        .site_controllers
        .iter()
        .find(|c| c.host_name == host)
        .and_then(|c| c.dpu_address)
        .ok_or_else(|| {
            eyre!("{host}: no control-plane /31 for it in forgeControlPlanePrefix to take the DPU end from")
        })?;
    Ok((dpu_end, "the DPU end of its control-plane /31"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checklists::fabric::{Scope, with_test_scope};
    use crate::fixture::Example;

    fn names(sd: &SiteDef, scope: Option<Scope>) -> (Vec<String>, Vec<&'static str>, Vec<bool>) {
        let (v, deferred) = with_test_scope(scope, || probe_hosts(sd));
        let local = v.iter().map(|x| x.target == Target::Local).collect();
        (v.into_iter().map(|x| x.name).collect(), deferred, local)
    }

    /// Without a scope the probe hosts of the site definition are the vantage points. With
    /// `services` the admin segment is probed from this host and the BMC probe host stays; with
    /// `pre-dpu` only this host remains and the BMC segment is deferred, naming the scope.
    #[test]
    fn a_scope_probes_the_admin_segment_from_this_host() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            assert_eq!(
                names(ctx.sd, None),
                (
                    vec![
                        "probeHosts.admin 10.10.60.250".to_string(),
                        "hosts.bmcProbeHost 10.10.250.20".to_string()
                    ],
                    vec![],
                    vec![false, false]
                )
            );
            assert_eq!(
                names(ctx.sd, Some(Scope::Services)),
                (
                    vec![
                        "this host (the staging host)".to_string(),
                        "hosts.bmcProbeHost 10.10.250.20".to_string()
                    ],
                    vec![],
                    vec![true, false]
                )
            );
            assert_eq!(
                names(ctx.sd, Some(Scope::PreDpu)),
                (
                    vec!["this host (the site controller)".to_string()],
                    vec!["the BMC segment (outside --scope pre-dpu)"],
                    vec![true]
                )
            );
        });
    }
}
