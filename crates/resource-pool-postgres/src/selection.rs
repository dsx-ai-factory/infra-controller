// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Select values from compact inventory and eligibility declarations.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{Ipv4Addr, Ipv6Addr};

use carbide_resource_pool_api::v1::address_prefix::Prefix;
use carbide_resource_pool_api::v1::eligibility::Entries;
use carbide_resource_pool_api::v1::value::Kind;
use carbide_resource_pool_api::v1::{AssignmentMode, Eligibility, Ipv6Prefix, Value, ValueDomain};
use tokio::time::Instant;
use tonic::Status;

/// Allocation selects a partition unless an exact claim names its value directly.
#[derive(Clone, Copy, Debug)]
pub(super) enum Selection<'a> {
    Automatic,
    Requested(&'a Value),
    Exact(&'a Value),
}

/// Selection expiry must not become an immutable rejection of a valid request.
#[derive(Debug, thiserror::Error)]
pub(super) enum SelectionError {
    #[error(transparent)]
    Request(#[from] Status),
    #[error("provider selection exceeded its deadline")]
    DeadlineExceeded,
}

/// `select` intersects inventory with the requested eligibility partition and
/// skips reservations without enumerating either range. Earlier declarations
/// determine the mode of overlapping values. Requested creation checks whether
/// its manual partition is exhausted before rejecting the particular value.
/// The caller supplies the database attempt's deadline so synchronous selection
/// cannot retain its pool lock indefinitely after that attempt expires.
pub(super) fn select(
    domain: ValueDomain,
    inventory: &[Eligibility],
    eligibility: &[Eligibility],
    reserved: &[Value],
    selection: Selection<'_>,
    deadline: Instant,
) -> Result<(Value, AssignmentMode), SelectionError> {
    select_with_checkpoint(domain, inventory, eligibility, reserved, selection, || {
        if Instant::now() >= deadline {
            return Err(SelectionError::DeadlineExceeded);
        }
        Ok(())
    })
}

/// Checkpoints cover each input and each interval/reservation visit. Keeping
/// this check injectable lets tests bound work without elapsed-time assertions.
fn select_with_checkpoint(
    domain: ValueDomain,
    inventory: &[Eligibility],
    eligibility: &[Eligibility],
    reserved: &[Value],
    selection: Selection<'_>,
    mut checkpoint: impl FnMut() -> Result<(), SelectionError>,
) -> Result<(Value, AssignmentMode), SelectionError> {
    checkpoint()?;
    let (requested, partition) = match selection {
        Selection::Automatic => (None, AssignmentMode::Automatic),
        Selection::Requested(value) => (
            Some(ValueKey::parse(value, domain)?),
            AssignmentMode::Manual,
        ),
        Selection::Exact(requested) => {
            return select_exact(
                domain,
                inventory,
                eligibility,
                reserved,
                requested,
                &mut checkpoint,
            );
        }
    };
    let mut inventory_spans = Vec::new();
    for entry in inventory {
        checkpoint()?;
        if let Some(span) = Span::from_entry(entry, domain)? {
            inventory_spans.push(span);
        }
    }
    // An empty provider has no capacity in either partition, regardless of the
    // number or overlap of the client's eligibility declarations.
    if inventory_spans.is_empty() {
        return Err(Status::resource_exhausted("no free values in the requested partition").into());
    }
    let mut eligibility_spans = Vec::new();
    for entry in eligibility {
        checkpoint()?;
        if let Some(span) = Span::from_entry(entry, domain)? {
            eligibility_spans.push((span, entry.assignment_mode()));
        }
    }
    let mut reserved_values = BTreeSet::new();
    for value in reserved {
        checkpoint()?;
        reserved_values.insert(ValueKey::parse(value, domain)?);
    }
    let mut partition_has_capacity = false;
    let mut covered = PriorCoverage::default();

    for (span, mode) in eligibility_spans {
        checkpoint()?;
        if partition == mode {
            for inventory in &inventory_spans {
                checkpoint()?;
                let Some(available) = span.intersection(*inventory) else {
                    continue;
                };
                let Some(first) =
                    covered.first_free(available, &reserved_values, &mut checkpoint)?
                else {
                    continue;
                };
                partition_has_capacity = true;
                let Some(requested) = requested else {
                    return Ok((first.into_value()?, mode));
                };
                if available.contains(requested)
                    && !covered.contains(requested)
                    && !reserved_values.contains(&requested)
                {
                    return Ok((requested.into_value()?, mode));
                }
            }
        }
        // Both modes claim their values before later declarations. Merging the
        // covered intervals avoids repeatedly rebuilding every uncovered gap.
        covered.insert(span, &mut checkpoint)?;
    }
    if !partition_has_capacity {
        return Err(Status::resource_exhausted("no free values in the requested partition").into());
    }
    Err(Status::failed_precondition("requested value is unavailable or ineligible").into())
}

/// Exact claims ask only whether one value is available. Shared membership
/// rules select its first matching mode without scanning free partition space.
fn select_exact(
    domain: ValueDomain,
    inventory: &[Eligibility],
    eligibility: &[Eligibility],
    reserved: &[Value],
    requested: &Value,
    checkpoint: &mut impl FnMut() -> Result<(), SelectionError>,
) -> Result<(Value, AssignmentMode), SelectionError> {
    requested.validate(domain)?;
    let mut in_inventory = false;
    for entry in inventory {
        checkpoint()?;
        if entry.contains(requested)? {
            in_inventory = true;
            break;
        }
    }
    if in_inventory {
        for value in reserved {
            checkpoint()?;
            value.validate(domain)?;
            if value == requested {
                return Err(Status::failed_precondition(
                    "requested value is unavailable or ineligible",
                )
                .into());
            }
        }
        for entry in eligibility {
            checkpoint()?;
            if entry.contains(requested)? {
                return Ok((requested.clone(), entry.assignment_mode()));
            }
        }
    }
    Err(Status::failed_precondition("requested value is unavailable or ineligible").into())
}

/// Equal numeric addresses remain different values across wire kinds and prefix
/// lengths. IPv6 prefix ordinals count whole prefixes, rather than addresses.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
enum ValueKind {
    Integer,
    Ipv4,
    Ipv6,
    Ipv6Prefix(u32),
}

/// `ValueKey` orders reservations within one value kind without losing signed
/// integer order or the final address in an IPv6 range.
#[derive(Clone, Copy, Debug, Eq, Ord, PartialEq, PartialOrd)]
struct ValueKey {
    kind: ValueKind,
    ordinal: u128,
}

impl ValueKey {
    /// `parse` uses the shared validator before converting wire bytes to an
    /// ordered scalar. Flipping an integer's sign bit preserves signed order.
    fn parse(value: &Value, domain: ValueDomain) -> Result<Self, Status> {
        value.validate(domain)?;
        let (kind, ordinal) = match value.kind.as_ref() {
            Some(Kind::Integer(value)) => (
                ValueKind::Integer,
                u128::from(u64::from_be_bytes(value.to_be_bytes()) ^ (1_u64 << 63)),
            ),
            Some(Kind::Ipv4(address)) => (
                ValueKind::Ipv4,
                u128::from(u32::from_be_bytes(address_bytes(address)?)),
            ),
            Some(Kind::Ipv6(address)) => (
                ValueKind::Ipv6,
                u128::from_be_bytes(address_bytes(address)?),
            ),
            Some(Kind::Ipv6Prefix(prefix)) => (
                ValueKind::Ipv6Prefix(prefix.prefix_len),
                u128::from_be_bytes(address_bytes(&prefix.network)?)
                    .checked_shr(128 - prefix.prefix_len)
                    .unwrap_or(0),
            ),
            None => return Err(Status::invalid_argument("value kind is required")),
        };
        Ok(Self { kind, ordinal })
    }

    /// `into_value` restores the exact wire kind after a free ordinal is found.
    fn into_value(self) -> Result<Value, Status> {
        match self.kind {
            ValueKind::Integer => {
                let unsigned = u64::try_from(self.ordinal)
                    .map_err(|_| Status::internal("integer reservation is out of range"))?;
                Ok(i64::from_be_bytes((unsigned ^ (1_u64 << 63)).to_be_bytes()).into())
            }
            ValueKind::Ipv4 => {
                let address = u32::try_from(self.ordinal)
                    .map_err(|_| Status::internal("IPv4 reservation is out of range"))?;
                Ok(Ipv4Addr::from(address).into())
            }
            ValueKind::Ipv6 => Ok(Ipv6Addr::from(self.ordinal).into()),
            ValueKind::Ipv6Prefix(prefix_len) => Ok(Value {
                kind: Some(Kind::Ipv6Prefix(Ipv6Prefix {
                    network: self
                        .ordinal
                        .checked_shl(128 - prefix_len)
                        .unwrap_or(0)
                        .to_be_bytes()
                        .to_vec(),
                    prefix_len,
                })),
            }),
        }
    }
}

/// `Span` includes both endpoints. Closed intervals represent a complete IPv6
/// `/0` without needing an exclusive endpoint beyond `u128::MAX`.
#[derive(Clone, Copy, Debug)]
struct Span {
    kind: ValueKind,
    first: u128,
    last: u128,
}

/// Earlier declarations own the union of these disjoint, ordered intervals.
/// Keeping value kind in the key separates address families and prefix lengths.
#[derive(Default)]
struct PriorCoverage {
    intervals: BTreeMap<ValueKey, u128>,
}

impl PriorCoverage {
    fn contains(&self, value: ValueKey) -> bool {
        self.intervals
            .range(..=value)
            .next_back()
            .is_some_and(|(first, last)| first.kind == value.kind && value.ordinal <= *last)
    }

    /// Merge overlap and adjacency once as declarations arrive, preserving their
    /// priority without keeping or revisiting the individual earlier entries.
    fn insert(
        &mut self,
        span: Span,
        checkpoint: &mut impl FnMut() -> Result<(), SelectionError>,
    ) -> Result<(), SelectionError> {
        checkpoint()?;
        let mut first = ValueKey {
            kind: span.kind,
            ordinal: span.first,
        };
        let mut last = span.last;
        if let Some((&prior, &prior_last)) = self.intervals.range(..=first).next_back()
            && prior.kind == first.kind
            && prior_last.saturating_add(1) >= first.ordinal
        {
            first = prior;
            last = last.max(prior_last);
            self.intervals.remove(&prior);
        }
        loop {
            checkpoint()?;
            let next = self
                .intervals
                .range(first..)
                .next()
                .map(|(&first, &last)| (first, last));
            let Some((next, next_last)) = next else {
                break;
            };
            if next.kind != first.kind || next.ordinal > last.saturating_add(1) {
                break;
            }
            last = last.max(next_last);
            self.intervals.remove(&next);
        }
        self.intervals.insert(first, last);
        Ok(())
    }

    /// Walk uncovered gaps lazily, stopping at the first available value. The
    /// caller retains declaration and inventory order; only gaps are numeric.
    fn first_free(
        &self,
        span: Span,
        reserved: &BTreeSet<ValueKey>,
        checkpoint: &mut impl FnMut() -> Result<(), SelectionError>,
    ) -> Result<Option<ValueKey>, SelectionError> {
        checkpoint()?;
        let mut first = ValueKey {
            kind: span.kind,
            ordinal: span.first,
        };
        let end = ValueKey {
            kind: span.kind,
            ordinal: span.last,
        };
        if let Some((prior, &last)) = self.intervals.range(..=first).next_back()
            && prior.kind == span.kind
            && last >= first.ordinal
        {
            if last >= span.last {
                return Ok(None);
            }
            first.ordinal = last + 1;
        }
        let mut cursor = first.ordinal;
        for (next, &last) in self.intervals.range(first..=end) {
            checkpoint()?;
            if cursor < next.ordinal {
                let gap = Span {
                    first: cursor,
                    last: next.ordinal - 1,
                    ..span
                };
                if let Some(value) = gap.first_free(reserved, checkpoint)? {
                    return Ok(Some(value));
                }
            }
            if last >= span.last {
                return Ok(None);
            }
            cursor = last + 1;
        }
        Span {
            first: cursor,
            ..span
        }
        .first_free(reserved, checkpoint)
    }
}

impl Span {
    /// `from_entry` translates the existing membership contract to one compact
    /// interval. Empty integer/address ranges and IPv4 `/32` contribute none.
    fn from_entry(entry: &Eligibility, domain: ValueDomain) -> Result<Option<Self>, Status> {
        entry.validate(domain)?;
        let (kind, first, last) = match entry.entries.as_ref() {
            Some(Entries::Value(value)) => {
                let value = ValueKey::parse(value, domain)?;
                (value.kind, value.ordinal, value.ordinal)
            }
            Some(Entries::Range(range)) => {
                let start = ValueKey::parse(
                    range
                        .start
                        .as_ref()
                        .ok_or_else(|| Status::invalid_argument("range start is required"))?,
                    domain,
                )?;
                let end = ValueKey::parse(
                    range
                        .end
                        .as_ref()
                        .ok_or_else(|| Status::invalid_argument("range end is required"))?,
                    domain,
                )?;
                if start.ordinal >= end.ordinal {
                    return Ok(None);
                }
                (start.kind, start.ordinal, end.ordinal - 1)
            }
            Some(Entries::AddressPrefix(prefix)) => match prefix.prefix.as_ref() {
                Some(Prefix::Ipv4(prefix)) => {
                    if prefix.prefix_len == 32 {
                        return Ok(None);
                    }
                    let first = u32::from_be_bytes(address_bytes(&prefix.network)?);
                    let host_mask = u32::MAX.checked_shr(prefix.prefix_len).unwrap_or(0);
                    (
                        ValueKind::Ipv4,
                        u128::from(first),
                        u128::from((first | host_mask) - 1),
                    )
                }
                Some(Prefix::Ipv6(prefix)) => {
                    let first = u128::from_be_bytes(address_bytes(&prefix.network)?);
                    let host_mask = u128::MAX.checked_shr(prefix.prefix_len).unwrap_or(0);
                    (ValueKind::Ipv6, first, first | host_mask)
                }
                None => return Err(Status::invalid_argument("address prefix is required")),
            },
            Some(Entries::DelegatedPrefix(delegation)) => {
                let prefix = delegation
                    .prefix
                    .as_ref()
                    .ok_or_else(|| Status::invalid_argument("delegation prefix is required"))?;
                let first = u128::from_be_bytes(address_bytes(&prefix.network)?);
                let host_mask = u128::MAX.checked_shr(prefix.prefix_len).unwrap_or(0);
                let child_host_bits = 128 - delegation.delegate_prefix_len;
                (
                    ValueKind::Ipv6Prefix(delegation.delegate_prefix_len),
                    first >> child_host_bits,
                    (first | host_mask) >> child_host_bits,
                )
            }
            None => return Err(Status::invalid_argument("definition entry is required")),
        };
        Ok(Some(Self { kind, first, last }))
    }

    /// `contains` compares exact value identity, including prefix length.
    fn contains(self, value: ValueKey) -> bool {
        self.kind == value.kind && self.first <= value.ordinal && value.ordinal <= self.last
    }

    /// `intersection` bounds selection by both provider inventory and the
    /// client's eligibility without joining different value kinds.
    fn intersection(self, other: Self) -> Option<Self> {
        let first = self.first.max(other.first);
        let last = self.last.min(other.last);
        (self.kind == other.kind && first <= last).then_some(Self {
            kind: self.kind,
            first,
            last,
        })
    }

    /// `first_free` visits only saved reservations inside this interval. A gap
    /// before the next reservation is immediately allocatable, even in `/0`.
    fn first_free(
        self,
        reserved: &BTreeSet<ValueKey>,
        checkpoint: &mut impl FnMut() -> Result<(), SelectionError>,
    ) -> Result<Option<ValueKey>, SelectionError> {
        let start = ValueKey {
            kind: self.kind,
            ordinal: self.first,
        };
        let end = ValueKey {
            kind: self.kind,
            ordinal: self.last,
        };
        let mut candidate = start;
        for value in reserved.range(start..=end) {
            checkpoint()?;
            if value.ordinal != candidate.ordinal {
                return Ok(Some(candidate));
            }
            if candidate.ordinal == self.last {
                return Ok(None);
            }
            candidate.ordinal += 1;
        }
        Ok(Some(candidate))
    }
}

/// `address_bytes` converts validated protobuf address storage without assuming
/// that every caller has already checked its length.
fn address_bytes<const N: usize>(address: &[u8]) -> Result<[u8; N], Status> {
    address
        .try_into()
        .map_err(|_| Status::invalid_argument(format!("address must contain {N} bytes")))
}

#[cfg(test)]
mod tests {
    use carbide_resource_pool_api::v1::{AddressPrefix, DelegatedPrefix, Ipv4Prefix, ValueRange};
    use carbide_test_support::Outcome::{FailsWith, Yields};
    use carbide_test_support::{Case, check_cases};
    use tonic::Code;

    use super::*;

    /// Pure selection cases use the normal attempt budget without waiting for
    /// it. Deadline behavior has a separate controlled-checkpoint regression.
    fn select_value(
        domain: ValueDomain,
        inventory: &[Eligibility],
        eligibility: &[Eligibility],
        reserved: &[Value],
        selection: Selection<'_>,
    ) -> Result<(Value, AssignmentMode), Code> {
        select(
            domain,
            inventory,
            eligibility,
            reserved,
            selection,
            Instant::now() + crate::DATABASE_TIMEOUT,
        )
        .map_err(|error| match error {
            SelectionError::Request(status) => status.code(),
            SelectionError::DeadlineExceeded => panic!("pure selection case exceeded its budget"),
        })
    }

    /// `entry` makes the first-match assignment mode explicit in test inputs.
    fn entry(mode: AssignmentMode, entries: Entries) -> Eligibility {
        Eligibility {
            assignment_mode: mode as i32,
            entries: Some(entries),
        }
    }

    /// `range` retains the wire contract's inclusive start and exclusive end.
    fn range(start: Value, end: Value) -> Entries {
        Entries::Range(ValueRange {
            start: Some(start),
            end: Some(end),
        })
    }

    /// `prefix` keeps whole-prefix fixtures readable without byte-array literals.
    fn prefix(network: &str, prefix_len: u32) -> Ipv6Prefix {
        Ipv6Prefix {
            network: network
                .parse::<Ipv6Addr>()
                .expect("valid IPv6 fixture")
                .octets()
                .to_vec(),
            prefix_len,
        }
    }

    /// `prefix_value` distinguishes one allocated subnet from its addresses.
    fn prefix_value(network: &str, prefix_len: u32) -> Value {
        Value {
            kind: Some(Kind::Ipv6Prefix(prefix(network, prefix_len))),
        }
    }

    /// The selector must preserve membership boundaries while finding a free
    /// value. Shared validation tests do not exercise this interval conversion.
    #[test]
    fn automatic_selection_preserves_wire_range_boundaries() {
        let cases = [
            // Signed order must not wrap the minimum past positive integers.
            Case {
                scenario: "signed minimum with its first value reserved",
                input: (
                    ValueDomain::Integer,
                    range(i64::MIN.into(), i64::MAX.into()),
                    vec![i64::MIN.into()],
                ),
                expect: Yields((i64::MIN + 1).into()),
            },
            // A singleton can include the maximum that a half-open range cannot.
            Case {
                scenario: "signed maximum singleton",
                input: (
                    ValueDomain::Integer,
                    Entries::Value(i64::MAX.into()),
                    vec![],
                ),
                expect: Yields(i64::MAX.into()),
            },
            // Filling a nonempty half-open range must not expose its endpoint.
            Case {
                scenario: "automatic range excludes its end after exhaustion",
                input: (
                    ValueDomain::Integer,
                    range(1.into(), 2.into()),
                    vec![1.into()],
                ),
                expect: FailsWith(Code::ResourceExhausted),
            },
            // IPv4 includes the network address even for a two-address prefix.
            Case {
                scenario: "IPv4 /31 contains its network address",
                input: (
                    ValueDomain::IpAddress,
                    Entries::AddressPrefix(AddressPrefix {
                        prefix: Some(Prefix::Ipv4(Ipv4Prefix {
                            network: vec![192, 0, 2, 0],
                            prefix_len: 31,
                        })),
                    }),
                    vec![],
                ),
                expect: Yields(Ipv4Addr::new(192, 0, 2, 0).into()),
            },
            // Reserving a /31's network address must not expose its broadcast.
            Case {
                scenario: "IPv4 /31 excludes its final address",
                input: (
                    ValueDomain::IpAddress,
                    Entries::AddressPrefix(AddressPrefix {
                        prefix: Some(Prefix::Ipv4(Ipv4Prefix {
                            network: vec![192, 0, 2, 0],
                            prefix_len: 31,
                        })),
                    }),
                    vec![Ipv4Addr::new(192, 0, 2, 0).into()],
                ),
                expect: FailsWith(Code::ResourceExhausted),
            },
            // Excluding broadcast makes an IPv4 /32 empty, rather than a singleton.
            Case {
                scenario: "IPv4 /32 contributes no value",
                input: (
                    ValueDomain::IpAddress,
                    Entries::AddressPrefix(AddressPrefix {
                        prefix: Some(Prefix::Ipv4(Ipv4Prefix {
                            network: vec![192, 0, 2, 1],
                            prefix_len: 32,
                        })),
                    }),
                    vec![],
                ),
                expect: FailsWith(Code::ResourceExhausted),
            },
            // Numeric progression must cross an address byte without truncation.
            Case {
                scenario: "IPv4 range crosses an octet boundary",
                input: (
                    ValueDomain::IpAddress,
                    range(
                        Ipv4Addr::new(192, 0, 2, 255).into(),
                        Ipv4Addr::new(192, 0, 3, 1).into(),
                    ),
                    vec![Ipv4Addr::new(192, 0, 2, 255).into()],
                ),
                expect: Yields(Ipv4Addr::new(192, 0, 3, 0).into()),
            },
            // This range cannot be expanded into rows or iterated before selection.
            Case {
                scenario: "IPv6 /0 skips only its saved reservations",
                input: (
                    ValueDomain::IpAddress,
                    Entries::AddressPrefix(AddressPrefix {
                        prefix: Some(Prefix::Ipv6(prefix("::", 0))),
                    }),
                    vec![Ipv6Addr::UNSPECIFIED.into(), Ipv6Addr::LOCALHOST.into()],
                ),
                expect: Yields(Ipv6Addr::from(2_u128).into()),
            },
            // Closed intervals retain the final possible IPv6 address.
            Case {
                scenario: "IPv6 final address singleton",
                input: (
                    ValueDomain::IpAddress,
                    Entries::AddressPrefix(AddressPrefix {
                        prefix: Some(Prefix::Ipv6(prefix(
                            "ffff:ffff:ffff:ffff:ffff:ffff:ffff:ffff",
                            128,
                        ))),
                    }),
                    vec![],
                ),
                expect: Yields(Ipv6Addr::from(u128::MAX).into()),
            },
            // Prefix ordinals advance by whole /1 networks, not single addresses.
            Case {
                scenario: "delegation reaches the final child of IPv6 /0",
                input: (
                    ValueDomain::Ipv6Prefix,
                    Entries::DelegatedPrefix(DelegatedPrefix {
                        prefix: Some(prefix("::", 0)),
                        delegate_prefix_len: 1,
                    }),
                    vec![prefix_value("::", 1)],
                ),
                expect: Yields(prefix_value("8000::", 1)),
            },
            // Delegated ordinals preserve a nonzero parent's network bits.
            Case {
                scenario: "nonzero parent advances to its final delegated child",
                input: (
                    ValueDomain::Ipv6Prefix,
                    Entries::DelegatedPrefix(DelegatedPrefix {
                        prefix: Some(prefix("2001:db8:1000::", 63)),
                        delegate_prefix_len: 64,
                    }),
                    vec![prefix_value("2001:db8:1000::", 64)],
                ),
                expect: Yields(prefix_value("2001:db8:1000:1::", 64)),
            },
            // The exclusive prefix endpoint is one whole child after the result.
            Case {
                scenario: "whole-prefix range advances by its prefix length",
                input: (
                    ValueDomain::Ipv6Prefix,
                    range(prefix_value("::", 64), prefix_value("0:0:0:2::", 64)),
                    vec![prefix_value("::", 64)],
                ),
                expect: Yields(prefix_value("0:0:0:1::", 64)),
            },
            // `/0` itself is a valid allocated value despite a 128-bit shift.
            Case {
                scenario: "whole default route singleton",
                input: (
                    ValueDomain::Ipv6Prefix,
                    Entries::Value(prefix_value("::", 0)),
                    vec![],
                ),
                expect: Yields(prefix_value("::", 0)),
            },
            // Existing integer/address definitions permit reversed empty ranges.
            Case {
                scenario: "reversed range has no capacity",
                input: (ValueDomain::Integer, range(2.into(), 1.into()), vec![]),
                expect: FailsWith(Code::ResourceExhausted),
            },
        ];
        check_cases(cases, |(domain, entries, reserved)| {
            let entries = [entry(AssignmentMode::Automatic, entries)];
            select_value(domain, &entries, &entries, &reserved, Selection::Automatic)
                .map(|(value, _)| value)
        });
    }

    /// Earlier declarations retain their mode through overlaps, including a
    /// small automatic island inside a later manual declaration.
    #[test]
    fn first_matching_mode_controls_selection_and_exact_assignment() {
        let inventory = [entry(AssignmentMode::Automatic, range(0.into(), 20.into()))];
        let eligibility = [
            entry(AssignmentMode::Automatic, Entries::Value(2.into())),
            entry(AssignmentMode::Manual, range(0.into(), 10.into())),
            entry(AssignmentMode::Automatic, range(0.into(), 20.into())),
        ];
        let automatic_value = 2.into();
        let manual_value = 3.into();
        let outside_value = 30.into();
        let cases = [
            // An earlier automatic island survives the following manual span.
            Case {
                scenario: "automatic island",
                input: (vec![], Selection::Automatic),
                expect: Yields((2.into(), AssignmentMode::Automatic)),
            },
            // After consuming the island, automatic allocation jumps past manual values.
            Case {
                scenario: "automatic allocation excludes the earlier manual range",
                input: (vec![2.into()], Selection::Automatic),
                expect: Yields((10.into(), AssignmentMode::Automatic)),
            },
            // Requested creation cannot take an automatic value from an overlapping manual range.
            Case {
                scenario: "requested creation preserves the first automatic mode",
                input: (vec![], Selection::Requested(&automatic_value)),
                expect: FailsWith(Code::FailedPrecondition),
            },
            // Requested creation succeeds for an available value in its manual partition.
            Case {
                scenario: "requested manual value",
                input: (vec![], Selection::Requested(&manual_value)),
                expect: Yields((3.into(), AssignmentMode::Manual)),
            },
            // Exact selection can use the automatic island without changing its mode.
            Case {
                scenario: "exact automatic value",
                input: (vec![], Selection::Exact(&automatic_value)),
                expect: Yields((2.into(), AssignmentMode::Automatic)),
            },
            // Exact selection can also use a manual value without making it automatic.
            Case {
                scenario: "exact manual value",
                input: (vec![], Selection::Exact(&manual_value)),
                expect: Yields((3.into(), AssignmentMode::Manual)),
            },
            // A free sibling cannot make an occupied manual value allocatable.
            Case {
                scenario: "occupied requested value while its partition has capacity",
                input: (vec![3.into()], Selection::Requested(&manual_value)),
                expect: FailsWith(Code::FailedPrecondition),
            },
            // Exact occupancy is a definite rejection, not a failed SQL insert.
            Case {
                scenario: "occupied exact value while another value is free",
                input: (vec![2.into()], Selection::Exact(&automatic_value)),
                expect: FailsWith(Code::FailedPrecondition),
            },
            // No free manual value takes precedence over an out-of-range requested value.
            Case {
                scenario: "requested creation reports partition exhaustion first",
                input: (
                    (0_i64..10)
                        .filter(|value| *value != 2)
                        .map(Value::from)
                        .collect(),
                    Selection::Requested(&outside_value),
                ),
                expect: FailsWith(Code::ResourceExhausted),
            },
            // Exact allocation has no partition-exhaustion error, even for the same inventory.
            Case {
                scenario: "exact rejection is independent of partition capacity",
                input: (
                    (0_i64..10)
                        .filter(|value| *value != 2)
                        .map(Value::from)
                        .collect(),
                    Selection::Exact(&outside_value),
                ),
                expect: FailsWith(Code::FailedPrecondition),
            },
        ];
        check_cases(cases, |(reserved, selection)| {
            select_value(
                ValueDomain::Integer,
                &inventory,
                &eligibility,
                &reserved,
                selection,
            )
        });
    }

    /// A client's wider eligibility does not create provider inventory. Both
    /// automatic and exact selection stay inside the independently owned range.
    #[test]
    fn eligibility_is_limited_by_provider_inventory() {
        let inventory = [entry(AssignmentMode::Automatic, range(5.into(), 8.into()))];
        let eligibility = [entry(AssignmentMode::Automatic, range(0.into(), 10.into()))];
        let below_inventory = 4.into();
        let inventory_end = 8.into();
        let last_inventory = 7.into();
        let cases = [
            // The first automatic value is the intersection's start.
            Case {
                scenario: "automatic intersection",
                input: Selection::Automatic,
                expect: Yields((5.into(), AssignmentMode::Automatic)),
            },
            // Eligibility below the provider's range cannot manufacture capacity.
            Case {
                scenario: "outside inventory",
                input: Selection::Exact(&below_inventory),
                expect: FailsWith(Code::FailedPrecondition),
            },
            // The provider's end remains exclusive after interval conversion.
            Case {
                scenario: "exclusive inventory endpoint",
                input: Selection::Exact(&inventory_end),
                expect: FailsWith(Code::FailedPrecondition),
            },
            // A final contained value remains available for exact selection.
            Case {
                scenario: "last inventory value",
                input: Selection::Exact(&last_inventory),
                expect: Yields((7.into(), AssignmentMode::Automatic)),
            },
        ];
        check_cases(cases, |selection| {
            select_value(
                ValueDomain::Integer,
                &inventory,
                &eligibility,
                &[],
                selection,
            )
        });
    }

    /// A huge ineligible partition must be subtracted as an interval rather
    /// than skipped one address at a time.
    #[test]
    fn automatic_selection_skips_a_large_manual_prefix() {
        let inventory = [entry(
            AssignmentMode::Automatic,
            Entries::AddressPrefix(AddressPrefix {
                prefix: Some(Prefix::Ipv6(prefix("::", 0))),
            }),
        )];
        let eligibility = [
            entry(
                AssignmentMode::Manual,
                Entries::AddressPrefix(AddressPrefix {
                    prefix: Some(Prefix::Ipv6(prefix("::", 1))),
                }),
            ),
            inventory[0].clone(),
        ];
        let (value, mode) = select_value(
            ValueDomain::IpAddress,
            &inventory,
            &eligibility,
            &[],
            Selection::Automatic,
        )
        .expect("allocate beyond the manual prefix");
        assert_eq!(
            value,
            Value::from("8000::".parse::<Ipv6Addr>().expect("valid IPv6 fixture"))
        );
        assert_eq!(mode, AssignmentMode::Automatic);
    }

    /// A reservation excludes its exact prefix value, not a containing network
    /// with another prefix length.
    #[test]
    fn reserved_prefix_identity_includes_its_length() {
        let entries = [entry(
            AssignmentMode::Automatic,
            Entries::Value(prefix_value("::", 64)),
        )];
        let cases = [
            // An overlapping /80 is another value under the provider contract.
            Case {
                scenario: "different prefix length",
                input: prefix_value("::", 80),
                expect: Yields((prefix_value("::", 64), AssignmentMode::Automatic)),
            },
            // The identical /64 excludes the pool's sole candidate.
            Case {
                scenario: "identical prefix value",
                input: prefix_value("::", 64),
                expect: FailsWith(Code::ResourceExhausted),
            },
        ];
        check_cases(cases, |reserved| {
            select_value(
                ValueDomain::Ipv6Prefix,
                &entries,
                &entries,
                &[reserved],
                Selection::Automatic,
            )
        });
    }

    /// Equal numeric addresses in different families cannot provide inventory
    /// or occupy a reservation for the other family.
    #[test]
    fn inventory_intersection_preserves_address_family() {
        let inventory = [entry(
            AssignmentMode::Automatic,
            Entries::Value(Ipv4Addr::from(1).into()),
        )];
        let eligibility = [entry(
            AssignmentMode::Automatic,
            Entries::Value(Ipv6Addr::LOCALHOST.into()),
        )];
        let error = select_value(
            ValueDomain::IpAddress,
            &inventory,
            &eligibility,
            &[],
            Selection::Automatic,
        )
        .expect_err("IPv4 inventory cannot issue an IPv6 address");
        assert_eq!(error, Code::ResourceExhausted);

        // A reserved IPv6 value must not consume the numerically equal IPv4
        // candidate when both inventory and eligibility admit that IPv4 value.
        assert_eq!(
            select_value(
                ValueDomain::IpAddress,
                &inventory,
                &inventory,
                &[Ipv6Addr::LOCALHOST.into()],
                Selection::Automatic,
            ),
            Ok((Ipv4Addr::from(1).into(), AssignmentMode::Automatic)),
        );
    }

    /// Sparse inventory and fragmented eligibility must not rebuild every prior
    /// gap. Count checkpoints so the regression never depends on CI speed.
    #[test]
    fn selection_avoids_repeated_overlap_work() {
        let declaration_count = 1_024_i64;
        let eligibility: Vec<_> = (0..declaration_count)
            .map(|index| {
                entry(
                    AssignmentMode::Automatic,
                    Entries::Value((index * 2).into()),
                )
            })
            .collect();
        let target: Value = ((declaration_count - 1) * 2).into();
        let inventory = vec![entry(
            AssignmentMode::Automatic,
            Entries::Value(target.clone()),
        )];
        let broad_inventory = entry(
            AssignmentMode::Automatic,
            range(0.into(), (declaration_count * 2 + 1).into()),
        );
        let mut fragmented: Vec<_> = (0..declaration_count)
            .map(|index| {
                entry(
                    AssignmentMode::Manual,
                    Entries::Value((index * 2 + 1).into()),
                )
            })
            .collect();
        fragmented.push(broad_inventory.clone());
        let cases = [
            // No inventory must skip all declaration subtraction and reservation scans.
            Case {
                scenario: "empty inventory",
                input: (vec![], eligibility.clone(), Selection::Automatic, 2),
                expect: FailsWith(Code::ResourceExhausted),
            },
            // Only the last declaration intersects inventory, bounding interval visits.
            Case {
                scenario: "one inventory value after many disjoint declarations",
                input: (
                    inventory.clone(),
                    eligibility.clone(),
                    Selection::Automatic,
                    6 * declaration_count,
                ),
                expect: Yields((target.clone(), AssignmentMode::Automatic)),
            },
            // Exact membership reaches the last entry without constructing free spans.
            Case {
                scenario: "exact target after many disjoint declarations",
                input: (
                    inventory,
                    eligibility,
                    Selection::Exact(&target),
                    declaration_count + 3,
                ),
                expect: Yields((target.clone(), AssignmentMode::Automatic)),
            },
            // Earlier Manual islands must not make finding the first Automatic
            // gap rebuild a growing fragment vector for every declaration.
            Case {
                scenario: "broad inventory with many earlier manual islands",
                input: (
                    vec![broad_inventory],
                    fragmented,
                    Selection::Automatic,
                    6 * declaration_count,
                ),
                expect: Yields((0.into(), AssignmentMode::Automatic)),
            },
        ];
        check_cases(
            cases,
            |(inventory, eligibility, selection, maximum_checkpoints)| {
                let mut checkpoints = 0;
                let result = select_with_checkpoint(
                    ValueDomain::Integer,
                    &inventory,
                    &eligibility,
                    &[],
                    selection,
                    || {
                        checkpoints += 1;
                        assert!(
                            checkpoints <= maximum_checkpoints,
                            "selection performed {checkpoints} checkpoints, limit {maximum_checkpoints}"
                        );
                        Ok(())
                    },
                );
                result.map_err(|error| match error {
                    SelectionError::Request(status) => status.code(),
                    SelectionError::DeadlineExceeded => panic!("unlimited checkpoint expired"),
                })
            },
        );
    }

    /// Expiry while scanning a dense reserved interval must escape as an
    /// infrastructure failure instead of claiming that its free value is absent.
    #[test]
    fn selection_observes_expiry_during_reservation_search() {
        let entries = [entry(
            AssignmentMode::Automatic,
            range(0.into(), 300.into()),
        )];
        let reserved: Vec<_> = (0_i64..256).map(Value::from).collect();
        // Input conversion consumes 259 checkpoints. Expire after that stage,
        // while first_free is walking consecutive occupied values.
        let mut checkpoints = 0;
        let result = select_with_checkpoint(
            ValueDomain::Integer,
            &entries,
            &entries,
            &reserved,
            Selection::Automatic,
            || {
                checkpoints += 1;
                if checkpoints == 300 {
                    return Err(SelectionError::DeadlineExceeded);
                }
                Ok(())
            },
        );
        assert!(matches!(result, Err(SelectionError::DeadlineExceeded)));
        assert_eq!(checkpoints, 300);

        // A fresh attempt still selects the original next value after expiry.
        assert_eq!(
            select_value(
                ValueDomain::Integer,
                &entries,
                &entries,
                &reserved,
                Selection::Automatic
            ),
            Ok((256.into(), AssignmentMode::Automatic)),
        );
    }

    /// The production deadline check also runs before a request with no work,
    /// independently of the controlled per-iteration checkpoint proof.
    #[test]
    fn expired_attempt_does_not_report_partition_exhaustion() {
        let result = select(
            ValueDomain::Integer,
            &[],
            &[],
            &[],
            Selection::Automatic,
            Instant::now(),
        );
        assert!(matches!(result, Err(SelectionError::DeadlineExceeded)));
    }
}
