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

//! BlueField generation identification from the card's own Redfish inventory.

use std::borrow::Cow;
use std::collections::HashSet;

use serde::{Deserialize, Serialize};

mod defaults;

use defaults::DEFAULT_BLUEFIELD_GENERATION_RULES;

use crate::hw::nvidia_bluefield;
use crate::pattern::Pattern;

/// Hardware generation of a BlueField card.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BlueFieldGeneration {
    BlueField2,
    BlueField3,
    BlueField4,
}

/// Product identity reported by an already identified BlueField BMC.
pub struct BmcInventory<'a, C> {
    /// The Product field of the Redfish service root, when reported.
    pub service_root_product: Option<&'a str>,
    /// The primary ComputerSystem.PartNumber, when reported.
    pub system_part_number: Option<&'a str>,
    /// Chassis inventory; only product chassis IDs contribute to identification.
    pub chassis: &'a [C],
}

/// Product identity reported by a chassis on a BlueField BMC.
pub struct ChassisInventory<'a> {
    /// The case-sensitive Redfish chassis ID.
    pub id: &'a str,
    /// The chassis model, when reported.
    pub model: Option<&'a str>,
    /// The chassis part number, when reported.
    pub part_number: Option<&'a str>,
}

/// Ordered site rules followed by the built-in BlueField BMC generation rules.
/// The TOML value is an array of rules with `id`, `conditions`, and `generation`.
/// Conditions are combined with AND; sources and patterns within each condition
/// are alternatives. The first complete match wins, including `generation = "unknown"`.
/// Generations are `bluefield2`, `bluefield3`, `bluefield4`, or `unknown`.
/// Sources are `service_root_product`, `chassis_model`, `system_part_number`,
/// and `chassis_part_number`; chassis sources consider only product chassis IDs.
/// Each pattern uses one of `exact`, `prefix`, or `contains`.
/// An empty array uses only built-in rules. Rule IDs must be unique, nonempty,
/// and unpadded; conditions, sources, and patterns must be nonempty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "Vec<BlueFieldGenerationRule>")]
pub struct BlueFieldBmcRules(Vec<BlueFieldGenerationRule>);

impl BlueFieldBmcRules {
    /// Whether identification uses only built-in rules, with no site overrides.
    pub fn uses_only_defaults(&self) -> bool {
        self.0.is_empty()
    }
}

/// Identifies a generation when every inventory condition matches.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct BlueFieldGenerationRule {
    id: Cow<'static, str>,
    conditions: Cow<'static, [InventoryCondition]>,
    #[serde(rename = "generation")]
    outcome: RuleOutcome,
}

/// Matches any listed source against any listed pattern.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InventoryCondition {
    sources: Cow<'static, [GenerationSource]>,
    patterns: Cow<'static, [Pattern]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
enum RuleOutcome {
    #[serde(rename = "unknown")]
    Unknown,
    #[serde(untagged)]
    Generation(BlueFieldGeneration),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum GenerationSource {
    /// The `Product` field at `/redfish/v1` on the card's own BMC.
    ServiceRootProduct,
    /// The `Model` field at `/redfish/v1/Chassis/{id}` on the card's own BMC,
    /// for one of the [product chassis IDs](nvidia_bluefield::PRODUCT_CHASSIS_IDS).
    ChassisModel,
    /// The primary ComputerSystem.PartNumber on the card's own BMC.
    SystemPartNumber,
    /// The PartNumber of a product chassis on the card's own BMC.
    ChassisPartNumber,
}

impl TryFrom<Vec<BlueFieldGenerationRule>> for BlueFieldBmcRules {
    type Error = String;

    fn try_from(rules: Vec<BlueFieldGenerationRule>) -> Result<Self, Self::Error> {
        let mut ids = HashSet::new();
        for (index, rule) in DEFAULT_BLUEFIELD_GENERATION_RULES
            .iter()
            .enumerate()
            .chain(rules.iter().enumerate())
        {
            let id = rule.id.as_ref();
            if id.is_empty() || id.trim() != id {
                return Err(format!(
                    "invalid BlueField BMC rule ID {id:?} at index {index}: expected a nonempty ID without leading or trailing whitespace"
                ));
            }
            if !ids.insert(id) {
                return Err(format!("duplicate BlueField BMC rule ID {id:?}"));
            }
            if rule.conditions.is_empty() {
                return Err(format!(
                    "BlueField BMC rule {id:?} requires at least one condition"
                ));
            }
            for (condition_index, condition) in rule.conditions.iter().enumerate() {
                if condition.sources.is_empty() || condition.patterns.is_empty() {
                    return Err(format!(
                        "BlueField BMC rule {id:?} condition {condition_index} requires at least one source and pattern"
                    ));
                }
                if condition
                    .patterns
                    .iter()
                    .any(|pattern| pattern.text().trim().is_empty())
                {
                    return Err(format!(
                        "BlueField BMC rule {id:?} condition {condition_index} has a blank pattern"
                    ));
                }
            }
        }
        Ok(Self(rules))
    }
}

/// Whether a primary Redfish ComputerSystem ID identifies the endpoint as a BlueField BMC.
pub fn is_bluefield_system_id(id: &str) -> bool {
    nvidia_bluefield::SYSTEM_IDS.contains(&id)
}

/// Whether the chassis can carry the BlueField card's product identity.
pub fn is_dpu_product_chassis_id(id: &str) -> bool {
    nvidia_bluefield::PRODUCT_CHASSIS_IDS.contains(&id)
}

impl<'a> From<&ChassisInventory<'a>> for ChassisInventory<'a> {
    fn from(inventory: &ChassisInventory<'a>) -> Self {
        Self {
            id: inventory.id,
            model: inventory.model,
            part_number: inventory.part_number,
        }
    }
}

impl<'a, C> BmcInventory<'a, C>
where
    &'a C: Into<ChassisInventory<'a>>,
{
    /// Identifies the card's generation using site rules first, then built-in rules.
    /// A rule matches when all its inventory conditions hold. An explicit Unknown
    /// rule or no matching rule yields `None`.
    /// This does not identify the card's operating mode.
    pub fn identify(&self, rules: &BlueFieldBmcRules) -> Option<BlueFieldGeneration> {
        self.identify_with_rules(rules.0.iter().chain(DEFAULT_BLUEFIELD_GENERATION_RULES))
    }

    fn identify_with_rules<'r>(
        &self,
        rules: impl IntoIterator<Item = &'r BlueFieldGenerationRule>,
    ) -> Option<BlueFieldGeneration> {
        for rule in rules {
            if rule
                .conditions
                .iter()
                .all(|condition| self.matches_condition(condition))
            {
                return match rule.outcome {
                    RuleOutcome::Generation(generation) => Some(generation),
                    RuleOutcome::Unknown => None,
                };
            }
        }
        None
    }

    fn matches_condition(&self, condition: &InventoryCondition) -> bool {
        condition
            .sources
            .iter()
            .any(|source| self.matches_source(*source, &condition.patterns))
    }

    fn matches_source(&self, source: GenerationSource, patterns: &[Pattern]) -> bool {
        let matches = |value: &str| patterns.iter().any(|pattern| pattern.matches(value));
        match source {
            GenerationSource::ServiceRootProduct => self.service_root_product.is_some_and(matches),
            GenerationSource::SystemPartNumber => self.system_part_number.is_some_and(matches),
            GenerationSource::ChassisModel => self
                .product_chassis()
                .any(|entry| entry.model.is_some_and(matches)),
            GenerationSource::ChassisPartNumber => self
                .product_chassis()
                .any(|entry| entry.part_number.is_some_and(matches)),
        }
    }

    fn product_chassis(&self) -> impl Iterator<Item = ChassisInventory<'a>> {
        self.chassis
            .iter()
            .map(Into::into)
            .filter(|entry: &ChassisInventory<'a>| is_dpu_product_chassis_id(entry.id))
    }
}

#[cfg(test)]
mod tests;
