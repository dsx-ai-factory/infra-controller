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

//! The vantage point the segment-wide fabric checks run from: a site controller, the control
//! plane's own view. A host inside a segment NICo manages is a vantage point of the `ingest`
//! checklist, not of `fabric`.

use std::net::IpAddr;

use eyre::eyre;

use crate::derived_values;
use crate::probe::Target;
use crate::sitedef::SiteDef;

pub(super) struct Vantage {
    pub(super) name: String,
    pub(super) target: Target,
    /// Whether the checks that ask the DPU network's questions may run from it: a site controller
    /// answers every question the control plane can.
    pub(super) admin: bool,
}

/// The vantage points of the control plane: the first site controller, over SSH to its `hostName`.
/// The second item says what a run lacks when the site states no controller.
pub(super) fn vantages(sd: &SiteDef) -> (Vec<Vantage>, Vec<&'static str>) {
    match sd.hosts.site_controllers.first() {
        Some(sc) => (
            vec![Vantage {
                name: format!("site controller {}", sc.host_name),
                target: Target::Ssh(sc.host_name.clone()),
                admin: true,
            }],
            Vec::new(),
        ),
        None => (Vec::new(), vec!["no site controller is stated"]),
    }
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
    use crate::fixture::Example;

    /// The vantage point is the first site controller, reached over SSH by its host name.
    #[test]
    fn the_vantage_point_is_the_first_site_controller() {
        let example = Example::new();
        example.with_ctx(|ctx| {
            let (v, deferred) = vantages(ctx.sd);
            assert!(deferred.is_empty());
            assert_eq!(v.len(), 1);
            assert_eq!(v[0].name, "site controller sc1");
            assert_eq!(v[0].target, Target::Ssh("sc1".to_string()));
            assert!(v[0].admin);
        });
    }
}
