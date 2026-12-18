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

//! PKey ranges of an InfiniBand fabric.

use std::collections::BTreeMap;
use std::ops::RangeInclusive;

use crate::ib_partition::PartitionKey;
use crate::resource_pool::{IntegerRange, Range};

/// PKeys that can be added to a fabric. `0x0` marks an empty PKey table entry
/// and `0x7fff` is the default partition.
const ASSIGNABLE_PKEYS: RangeInclusive<u16> = 0x1..=0x7ffe;

/// `PkeyRange` is a run of consecutive PKeys that share an assignment mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PkeyRange {
    first: PartitionKey,
    last: PartitionKey,
    auto_assign: bool,
}

#[derive(thiserror::Error, Debug, Clone, Copy, PartialEq, Eq)]
pub enum PkeyRangeError {
    #[error("PKey range {first} to {last} ends before it starts")]
    Reversed {
        first: PartitionKey,
        last: PartitionKey,
    },
    #[error("PKey {0:#x} is in more than one range")]
    Overlap(u16),
    #[error("PKey {0:#x} is outside 0x1 to 0x7ffe")]
    NotAssignable(u16),
    #[error("PKey {0:#x} is already in the fabric and cannot be removed")]
    Removed(u16),
    #[error("PKey {0:#x} is already in the fabric and its auto_assign value cannot change")]
    ModeChanged(u16),
    #[error("pool value {0} is not a PKey")]
    NotAPkey(i64),
}

impl PkeyRange {
    /// `new` builds a range that includes both `first` and `last`.
    pub fn new(
        first: PartitionKey,
        last: PartitionKey,
        auto_assign: bool,
    ) -> Result<Self, PkeyRangeError> {
        if first > last {
            return Err(PkeyRangeError::Reversed { first, last });
        }
        Ok(Self {
            first,
            last,
            auto_assign,
        })
    }

    /// First PKey of the range.
    pub fn first(&self) -> PartitionKey {
        self.first
    }

    /// Last PKey of the range. The range includes it.
    pub fn last(&self) -> PartitionKey {
        self.last
    }

    /// Whether a partition that requests no PKey can be given one from this range.
    pub fn auto_assign(&self) -> bool {
        self.auto_assign
    }
}

impl TryFrom<IntegerRange> for PkeyRange {
    type Error = PkeyRangeError;

    fn try_from(range: IntegerRange) -> Result<Self, Self::Error> {
        let pkey = |value: i64| {
            u16::try_from(value)
                .ok()
                .and_then(|value| PartitionKey::try_from(value).ok())
                .ok_or(PkeyRangeError::NotAPkey(value))
        };
        Self::new(pkey(range.first)?, pkey(range.last)?, range.auto_assign)
    }
}

impl From<PkeyRange> for Range {
    /// A pool definition range excludes its end.
    fn from(range: PkeyRange) -> Self {
        Self {
            start: u16::from(range.first).to_string(),
            end: (u32::from(u16::from(range.last)) + 1).to_string(),
            auto_assign: range.auto_assign,
        }
    }
}

/// `added_pkeys` checks the complete list of ranges requested for a fabric
/// against the ranges the fabric has. It returns the PKeys the list adds, in
/// ascending order.
///
/// PKeys are never removed, so the list must include every PKey the fabric has
/// with its assignment mode unchanged. An added PKey must be between `0x1` and
/// `0x7ffe`.
pub fn added_pkeys(
    requested: &[PkeyRange],
    stored: &[PkeyRange],
) -> Result<Vec<u16>, PkeyRangeError> {
    let requested_modes = pkeys(requested).try_fold(
        BTreeMap::new(),
        |mut modes, (pkey, auto_assign)| match modes.insert(pkey, auto_assign) {
            None => Ok(modes),
            Some(_) => Err(PkeyRangeError::Overlap(pkey)),
        },
    )?;
    let stored_modes: BTreeMap<u16, bool> = pkeys(stored).collect();

    if let Some((&pkey, _)) = stored_modes
        .iter()
        .find(|(pkey, auto_assign)| requested_modes.get(*pkey) != Some(*auto_assign))
    {
        return Err(if requested_modes.contains_key(&pkey) {
            PkeyRangeError::ModeChanged(pkey)
        } else {
            PkeyRangeError::Removed(pkey)
        });
    }
    let added_pkeys: Vec<u16> = requested_modes
        .into_keys()
        .filter(|pkey| !stored_modes.contains_key(pkey))
        .collect();
    if let Some(&pkey) = added_pkeys
        .iter()
        .find(|pkey| !ASSIGNABLE_PKEYS.contains(*pkey))
    {
        return Err(PkeyRangeError::NotAssignable(pkey));
    }

    Ok(added_pkeys)
}

/// Every PKey of `ranges` with its assignment mode.
fn pkeys(ranges: &[PkeyRange]) -> impl Iterator<Item = (u16, bool)> + '_ {
    ranges.iter().flat_map(|range| {
        (u16::from(range.first)..=u16::from(range.last)).map(move |pkey| (pkey, range.auto_assign))
    })
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::scenarios;

    use super::*;

    /// `range` builds a range from PKeys the test knows to be valid.
    fn range(first: u16, last: u16, auto_assign: bool) -> PkeyRange {
        PkeyRange::new(
            PartitionKey::try_from(first).unwrap(),
            PartitionKey::try_from(last).unwrap(),
            auto_assign,
        )
        .unwrap()
    }

    #[test]
    fn finds_the_pkeys_a_requested_list_adds() {
        // An auto-assign range and one PKey kept for explicit requests.
        let stored = || vec![range(0x100, 0x1ff, true), range(0x300, 0x300, false)];
        let with_stored = |added: PkeyRange| {
            let mut ranges = stored();
            ranges.push(added);
            ranges
        };

        scenarios!(
            run = |(stored, requested): (Vec<PkeyRange>, Vec<PkeyRange>)| {
                added_pkeys(&requested, &stored)
            };
            "accepted lists" {
                (stored(), stored()) => Yields(vec![]),
                (stored(), vec![range(0x100, 0x2ff, true), range(0x300, 0x300, false)])
                    => Yields((0x200..=0x2ff).collect()),
                (stored(), with_stored(range(0x400, 0x40f, false))) => Yields((0x400..=0x40f).collect()),
                (stored(), with_stored(range(0x1, 0x1, true))) => Yields(vec![0x1]),
                (stored(), with_stored(range(0x7ffe, 0x7ffe, true))) => Yields(vec![0x7ffe]),
                // The stored range can be declared in other pieces.
                (
                    stored(),
                    vec![range(0x100, 0x17f, true), range(0x180, 0x1ff, true), range(0x300, 0x300, false)],
                ) => Yields(vec![]),
                // A PKey the fabric already has can stay outside the bounds for added PKeys.
                (vec![range(0x0, 0xf, true)], vec![range(0x0, 0x1f, true)]) => Yields((0x10..=0x1f).collect()),
            }

            "PKeys the fabric has must stay as they are" {
                (stored(), vec![range(0x100, 0x1fe, true), range(0x300, 0x300, false)])
                    => FailsWith(PkeyRangeError::Removed(0x1ff)),
                (stored(), vec![range(0x100, 0x1ff, true)]) => FailsWith(PkeyRangeError::Removed(0x300)),
                (stored(), vec![]) => FailsWith(PkeyRangeError::Removed(0x100)),
                (stored(), vec![range(0x100, 0x1ff, true), range(0x300, 0x300, true)])
                    => FailsWith(PkeyRangeError::ModeChanged(0x300)),
            }

            "rejected additions" {
                (stored(), with_stored(range(0x0, 0x0, true))) => FailsWith(PkeyRangeError::NotAssignable(0x0)),
                (stored(), with_stored(range(0x7fff, 0x7fff, true)))
                    => FailsWith(PkeyRangeError::NotAssignable(0x7fff)),
                (stored(), with_stored(range(0x1ff, 0x2ff, false))) => FailsWith(PkeyRangeError::Overlap(0x1ff)),
            }
        );
    }

    #[test]
    fn converts_pool_ranges_to_pkey_ranges() {
        scenarios!(
            run = |(first, last): (i64, i64)| {
                PkeyRange::try_from(IntegerRange {
                    first,
                    last,
                    auto_assign: false,
                })
            };
            "pool values" {
                (0x100, 0x1ff) => Yields(range(0x100, 0x1ff, false)),
                (0x0, 0x7fff) => Yields(range(0x0, 0x7fff, false)),
                (0x100, 0x8000) => FailsWith(PkeyRangeError::NotAPkey(0x8000)),
                (-1, 0x100) => FailsWith(PkeyRangeError::NotAPkey(-1)),
            }
        );
    }

    #[test]
    fn rejects_a_range_that_ends_before_it_starts() {
        let first = PartitionKey::try_from(0x200).unwrap();
        let last = PartitionKey::try_from(0x100).unwrap();

        assert_eq!(
            PkeyRange::new(first, last, true),
            Err(PkeyRangeError::Reversed { first, last })
        );
    }

    #[test]
    fn pool_definition_range_excludes_its_end() {
        assert_eq!(
            Range::from(range(0x100, 0x3ff, false)),
            Range {
                start: "256".to_string(),
                end: "1024".to_string(),
                auto_assign: false,
            }
        );
    }
}
