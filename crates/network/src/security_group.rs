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

//! How a network security group rule is tracked and how many rendered rules
//! it becomes. Core counts with these at write time and the DPU agent at
//! render time, so the API refuses the groups the agent would refuse.

/// The protocol of a rule, as far as tracking and counting are concerned.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuleProtocol {
    Any,
    Tcp,
    Udp,
    Icmp,
    Icmp6,
}

/// The fields of a rule that decide whether it can track connections.
#[derive(Clone, Copy, Debug)]
pub struct TrackingShape {
    pub ipv6: bool,
    pub egress: bool,
    pub permit: bool,
    pub protocol: RuleProtocol,
    pub has_src_port: bool,
    pub has_dst_port: bool,
}

impl TrackingShape {
    /// Whether the rule tracks connections when its group and the site are
    /// stateful. A denial opens no connection. A source port marks a rule
    /// written for return traffic, which stays untracked. IPv6 keeps the
    /// narrower egress rule until it is verified on hardware.
    pub fn can_be_tracked(&self) -> bool {
        self.permit
            && !self.has_src_port
            && if self.ipv6 {
                self.egress
                    && matches!(self.protocol, RuleProtocol::Tcp | RuleProtocol::Udp)
                    && self.has_dst_port
            } else {
                matches!(
                    self.protocol,
                    RuleProtocol::Tcp | RuleProtocol::Udp | RuleProtocol::Icmp | RuleProtocol::Any
                )
            }
    }
}

/// The port range a rule renders with, or `None` when it renders without a
/// port match. A range over every usable port renders as one rule without a
/// port match instead of one rule per port.
pub fn rendered_port_range(start: Option<u32>, end: Option<u32>) -> Option<(u32, u32)> {
    let (start, end) = (start?, end?);
    if start <= 1 && end >= u32::from(u16::MAX) {
        return None;
    }
    Some((start, end))
}

/// The size of a rule once its prefixes and ports are expanded.
#[derive(Clone, Copy, Debug)]
pub struct RuleSize {
    pub src_prefixes: usize,
    pub dst_prefixes: usize,
    pub src_ports: Option<(u32, u32)>,
    pub dst_ports: Option<(u32, u32)>,
    /// A tracked `any` permit renders as tracked TCP, UDP and ICMP rules
    /// followed by itself untracked.
    pub tracked_any: bool,
}

impl RuleSize {
    /// The number of rules this rule renders to, saturating at `usize::MAX`.
    pub fn rendered_rule_count(&self) -> usize {
        let ports = |range: Option<(u32, u32)>| match range {
            None => 1,
            Some((start, end)) => end.saturating_sub(start) as usize + 1,
        };
        let protocols = if self.tracked_any { 4 } else { 1 };
        [
            self.src_prefixes,
            self.dst_prefixes,
            ports(self.src_ports),
            ports(self.dst_ports),
            protocols,
        ]
        .into_iter()
        .fold(1, usize::saturating_mul)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;

    const PERMIT_ANY_V4: TrackingShape = TrackingShape {
        ipv6: false,
        egress: true,
        permit: true,
        protocol: RuleProtocol::Any,
        has_src_port: false,
        has_dst_port: false,
    };

    #[test]
    fn tracking_follows_action_family_protocol_and_ports() {
        value_scenarios!(
            run = |shape: TrackingShape| shape.can_be_tracked();
            "IPv4 permits of TCP, UDP, ICMP and any are tracked in both directions" {
                PERMIT_ANY_V4 => true,
                TrackingShape { egress: false, ..PERMIT_ANY_V4 } => true,
                TrackingShape { protocol: RuleProtocol::Icmp, egress: false, ..PERMIT_ANY_V4 } => true,
                TrackingShape { protocol: RuleProtocol::Udp, has_dst_port: true, ..PERMIT_ANY_V4 } => true,
            }

            "denials and rules with a source port stay untracked" {
                TrackingShape { permit: false, ..PERMIT_ANY_V4 } => false,
                TrackingShape { protocol: RuleProtocol::Tcp, has_src_port: true, ..PERMIT_ANY_V4 } => false,
            }

            "IPv6 tracks only egress TCP and UDP with a destination port" {
                TrackingShape { ipv6: true, protocol: RuleProtocol::Tcp, has_dst_port: true, ..PERMIT_ANY_V4 } => true,
                TrackingShape { ipv6: true, protocol: RuleProtocol::Tcp, ..PERMIT_ANY_V4 } => false,
                TrackingShape { ipv6: true, protocol: RuleProtocol::Tcp, has_dst_port: true, egress: false, ..PERMIT_ANY_V4 } => false,
                TrackingShape { ipv6: true, ..PERMIT_ANY_V4 } => false,
                TrackingShape { ipv6: true, protocol: RuleProtocol::Icmp6, ..PERMIT_ANY_V4 } => false,
            }
        );
    }

    #[test]
    fn a_range_over_every_port_renders_without_a_port() {
        value_scenarios!(
            run = |(start, end): (Option<u32>, Option<u32>)| rendered_port_range(start, end);
            "no port" {
                (None, None) => None,
            }

            "every port, from 0 or from 1" {
                (Some(0), Some(65535)) => None,
                (Some(1), Some(65535)) => None,
            }

            "anything narrower keeps its range" {
                (Some(2), Some(65535)) => Some((2, 65535)),
                (Some(1), Some(65534)) => Some((1, 65534)),
                (Some(443), Some(443)) => Some((443, 443)),
            }
        );
    }

    #[test]
    fn rendered_rule_count_multiplies_prefixes_ports_and_protocols() {
        let one = RuleSize {
            src_prefixes: 1,
            dst_prefixes: 1,
            src_ports: None,
            dst_ports: None,
            tracked_any: false,
        };
        value_scenarios!(
            run = |size: RuleSize| size.rendered_rule_count();
            "a rule without ports is one rule" {
                one => 1,
            }

            "a port range counts each port" {
                RuleSize { dst_ports: Some((30000, 32767)), ..one } => 2768,
                RuleSize { src_ports: Some((80, 81)), dst_ports: Some((90, 92)), ..one } => 6,
            }

            "prefix lists multiply" {
                RuleSize { src_prefixes: 3, dst_prefixes: 2, dst_ports: Some((22, 22)), ..one } => 6,
            }

            "a tracked any permit renders as four" {
                RuleSize { tracked_any: true, ..one } => 4,
                RuleSize { tracked_any: true, src_prefixes: 2, ..one } => 8,
            }

            "huge products saturate" {
                RuleSize { src_prefixes: usize::MAX, dst_prefixes: 2, ..one } => usize::MAX,
            }
        );
    }
}
