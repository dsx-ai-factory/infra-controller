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

use std::borrow::Cow;

use super::{
    BlueFieldBmcRules, BlueFieldGeneration, BlueFieldGenerationRule, BmcInventory,
    ChassisInventory, GenerationSource, InventoryCondition, RuleOutcome,
};
use crate::pattern::exact;

#[test]
fn identical_names_match_only_their_declared_redfish_source() {
    const RULES: &[BlueFieldGenerationRule] = &[
        BlueFieldGenerationRule {
            id: Cow::Borrowed("test-rule-0"),
            conditions: Cow::Borrowed(&[InventoryCondition {
                sources: Cow::Borrowed(&[GenerationSource::ServiceRootProduct]),
                patterns: Cow::Borrowed(&[exact("shared name")]),
            }]),
            outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
        },
        BlueFieldGenerationRule {
            id: Cow::Borrowed("test-rule-1"),
            conditions: Cow::Borrowed(&[InventoryCondition {
                sources: Cow::Borrowed(&[GenerationSource::ChassisModel]),
                patterns: Cow::Borrowed(&[exact("shared name")]),
            }]),
            outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField4),
        },
    ];
    for (root_product, chassis_model, expected) in [
        (
            Some("shared name"),
            None,
            Some(BlueFieldGeneration::BlueField3),
        ),
        (
            None,
            Some("shared name"),
            Some(BlueFieldGeneration::BlueField4),
        ),
        (
            Some("shared name"),
            Some("shared name"),
            Some(BlueFieldGeneration::BlueField3),
        ),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: root_product,
                system_part_number: None,
                chassis: &[ChassisInventory {
                    id: "Card1",
                    model: chassis_model,
                    part_number: None,
                }],
            }
            .identify_with_rules(RULES),
            expected,
            "ServiceRoot.Product={root_product:?}, Card1.Model={chassis_model:?}"
        );
    }
}

#[test]
fn identical_part_numbers_match_only_their_declared_redfish_source() {
    use BlueFieldGeneration::{BlueField3, BlueField4};

    const SYSTEM_RULE: BlueFieldGenerationRule = BlueFieldGenerationRule {
        id: Cow::Borrowed("test-rule-2"),
        conditions: Cow::Borrowed(&[InventoryCondition {
            sources: Cow::Borrowed(&[GenerationSource::SystemPartNumber]),
            patterns: Cow::Borrowed(&[exact("shared part number")]),
        }]),
        outcome: RuleOutcome::Generation(BlueField3),
    };
    const CHASSIS_RULE: BlueFieldGenerationRule = BlueFieldGenerationRule {
        id: Cow::Borrowed("test-rule-3"),
        conditions: Cow::Borrowed(&[InventoryCondition {
            sources: Cow::Borrowed(&[GenerationSource::ChassisPartNumber]),
            patterns: Cow::Borrowed(&[exact("shared part number")]),
        }]),
        outcome: RuleOutcome::Generation(BlueField4),
    };
    const RULES: &[BlueFieldGenerationRule] = &[SYSTEM_RULE, CHASSIS_RULE];
    for (system_part_number, chassis_part_number, expected) in [
        (Some("shared part number"), None, Some(BlueField3)),
        (None, Some("shared part number"), Some(BlueField4)),
        (
            Some("shared part number"),
            Some("shared part number"),
            Some(BlueField3),
        ),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: None,
                system_part_number,
                chassis: &[ChassisInventory {
                    id: "Card1",
                    model: None,
                    part_number: chassis_part_number,
                }],
            }
            .identify_with_rules(RULES),
            expected,
            "ComputerSystem.PartNumber={system_part_number:?}, Card1.PartNumber={chassis_part_number:?}"
        );
    }

    let inventory = BmcInventory {
        service_root_product: None,
        system_part_number: Some("shared part number"),
        chassis: &[ChassisInventory {
            id: "Card1",
            model: None,
            part_number: Some("shared part number"),
        }],
    };
    assert_eq!(
        inventory.identify_with_rules(&[CHASSIS_RULE, SYSTEM_RULE]),
        Some(BlueField4)
    );
}

#[test]
fn compound_unknown_rule_is_terminal_and_requires_every_condition() {
    use BlueFieldGeneration::{BlueField2, BlueField3};

    const MODEL: InventoryCondition = InventoryCondition {
        sources: Cow::Borrowed(&[GenerationSource::ServiceRootProduct]),
        patterns: Cow::Borrowed(&[exact("model")]),
    };
    const PART_NUMBER: InventoryCondition = InventoryCondition {
        sources: Cow::Borrowed(&[GenerationSource::SystemPartNumber]),
        patterns: Cow::Borrowed(&[exact("part")]),
    };
    const EXCLUDE: BlueFieldGenerationRule = BlueFieldGenerationRule {
        id: Cow::Borrowed("test-rule-4"),
        conditions: Cow::Borrowed(&[MODEL, PART_NUMBER]),
        outcome: RuleOutcome::Unknown,
    };
    const MODEL_RULE: BlueFieldGenerationRule = BlueFieldGenerationRule {
        id: Cow::Borrowed("test-rule-5"),
        conditions: Cow::Borrowed(&[MODEL]),
        outcome: RuleOutcome::Generation(BlueField2),
    };
    const PART_NUMBER_RULE: BlueFieldGenerationRule = BlueFieldGenerationRule {
        id: Cow::Borrowed("test-rule-6"),
        conditions: Cow::Borrowed(&[PART_NUMBER]),
        outcome: RuleOutcome::Generation(BlueField3),
    };
    const RULES: &[BlueFieldGenerationRule] = &[EXCLUDE, MODEL_RULE, PART_NUMBER_RULE];
    const INVENTORY: BmcInventory<'static, ChassisInventory<'static>> = BmcInventory {
        service_root_product: Some("model"),
        system_part_number: Some("part"),
        chassis: &[],
    };
    for (scenario, inventory, rules, expected) in [
        (
            "matching exclusion stops before positive rules",
            INVENTORY,
            RULES,
            None,
        ),
        (
            "matching only the first condition continues to a positive rule",
            BmcInventory {
                system_part_number: None,
                ..INVENTORY
            },
            RULES,
            Some(BlueField2),
        ),
        (
            "matching only the second condition continues to a positive rule",
            BmcInventory {
                service_root_product: None,
                ..INVENTORY
            },
            RULES,
            Some(BlueField3),
        ),
        (
            "positive rule before the exclusion wins",
            INVENTORY,
            &[PART_NUMBER_RULE, EXCLUDE, MODEL_RULE],
            Some(BlueField3),
        ),
    ] {
        assert_eq!(inventory.identify_with_rules(rules), expected, "{scenario}");
    }
}

#[test]
fn generation_from_part_numbers() {
    use BlueFieldGeneration::{BlueField2, BlueField3, BlueField4};

    for (part_number, expected) in [
        ("MBF2H332A-AEEOT", Some(BlueField2)),
        ("900-9D3B6-00CV-AA0", Some(BlueField3)),
        ("SN37B36732", Some(BlueField3)),
        ("SN37C16116", Some(BlueField3)),
        ("SN37B36732XYZ", None),
        ("SN37C16116XYZ", None),
        ("900-9D3B4-00EN-EA0", Some(BlueField3)),
        ("900-9D3D4-00EN-HA0", Some(BlueField3)),
        ("900-9D4B4-00EN-EA0", Some(BlueField4)),
        (" 900-9d4a4-00en-ea0 ", Some(BlueField4)),
        ("BlueField", None),
        ("unknown", None),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: None,
                system_part_number: Some(part_number),
                chassis: &[] as &[ChassisInventory<'_>],
            }
            .identify(&BlueFieldBmcRules::default()),
            expected,
            "ComputerSystem.PartNumber={part_number:?}"
        );
    }
}

#[test]
fn part_number_fallback_respects_model_precedence_and_inventory_scope() {
    use BlueFieldGeneration::{BlueField3, BlueField4};

    const BF3: &str = "900-9D3B6-00CV-AA0";
    const BF4: &str = "900-9D4B4-00EN-EA0";

    for (scenario, root_product, system_part_number, chassis, expected) in [
        (
            "root model overrides conflicting part numbers",
            Some("B4240V"),
            Some(BF3),
            vec![ChassisInventory {
                id: "Card1",
                model: None,
                part_number: Some(BF4),
            }],
            Some(BlueField4),
        ),
        (
            "chassis model overrides system part number",
            None,
            Some(BF4),
            vec![ChassisInventory {
                id: "Card1",
                model: Some("BlueField-3 DPU"),
                part_number: None,
            }],
            Some(BlueField3),
        ),
        (
            "model rule precedes part number rules regardless of chassis order",
            None,
            Some(BF3),
            vec![
                ChassisInventory {
                    id: "Card1",
                    model: None,
                    part_number: Some(BF4),
                },
                ChassisInventory {
                    id: "Bluefield_BMC",
                    model: Some("BlueField-3 DPU"),
                    part_number: None,
                },
            ],
            Some(BlueField3),
        ),
        (
            "explicit root and chassis model exclusion precedes part number rules",
            Some("B4240V"),
            Some(BF3),
            vec![ChassisInventory {
                id: "Card1",
                model: Some("BlueField-3 DPU"),
                part_number: None,
            }],
            None,
        ),
        (
            "explicit chassis model exclusion precedes part number rules",
            None,
            Some(BF3),
            vec![
                ChassisInventory {
                    id: "Card1",
                    model: Some("BlueField-3 DPU"),
                    part_number: None,
                },
                ChassisInventory {
                    id: "Bluefield_BMC",
                    model: Some("B4240"),
                    part_number: None,
                },
            ],
            None,
        ),
        (
            "all product chassis supply part numbers",
            Some("Nvidia-BMCMezz"),
            Some("unknown"),
            vec![
                ChassisInventory {
                    id: "Card1",
                    model: Some("unknown"),
                    part_number: Some("unknown"),
                },
                ChassisInventory {
                    id: "Bluefield_BMC",
                    model: None,
                    part_number: Some(BF3),
                },
                ChassisInventory {
                    id: "BlueField_BMC_0",
                    model: None,
                    part_number: Some(BF3),
                },
            ],
            Some(BlueField3),
        ),
        (
            "first part number rule wins across system and chassis",
            None,
            Some(BF4),
            vec![ChassisInventory {
                id: "Card1",
                model: None,
                part_number: Some(BF3),
            }],
            Some(BlueField3),
        ),
        (
            "first part number rule wins across product chassis",
            None,
            None,
            vec![
                ChassisInventory {
                    id: "Card1",
                    model: None,
                    part_number: Some(BF4),
                },
                ChassisInventory {
                    id: "Bluefield_BMC",
                    model: None,
                    part_number: Some(BF3),
                },
                ChassisInventory {
                    id: "BlueField_BMC_0",
                    model: None,
                    part_number: Some(BF3),
                },
            ],
            Some(BlueField3),
        ),
        (
            "irrelevant chassis cannot conflict with recognized part number",
            None,
            Some(BF3),
            vec![ChassisInventory {
                id: "OtherChassis",
                model: Some("B4240"),
                part_number: Some(BF4),
            }],
            Some(BlueField3),
        ),
        (
            "irrelevant chassis cannot identify generation",
            None,
            None,
            vec![ChassisInventory {
                id: "OtherChassis",
                model: None,
                part_number: Some(BF3),
            }],
            None,
        ),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: root_product,
                system_part_number,
                chassis: &chassis,
            }
            .identify(&BlueFieldBmcRules::default()),
            expected,
            "{scenario}"
        );
    }
}

#[test]
fn generation_from_card_bmc_inventory() {
    for (product, chassis_id, model, expected) in [
        // The mezzanine is the BMC component on older BF3 firmware.
        (
            "Nvidia-BMCMezz",
            "Card1",
            "Bluefield 3 SmartNIC Main Card",
            Some(BlueFieldGeneration::BlueField3),
        ),
        (
            "B4240",
            "Bluefield_BMC",
            "B4240",
            Some(BlueFieldGeneration::BlueField4),
        ),
        (
            "B4240V",
            "Bluefield_BMC",
            "B4240V",
            Some(BlueFieldGeneration::BlueField4),
        ),
        (
            "BlueField-4",
            "BlueField_BMC_0",
            "BlueField-4",
            Some(BlueFieldGeneration::BlueField4),
        ),
        (
            "B4240V",
            "Card1",
            "N/A",
            Some(BlueFieldGeneration::BlueField4),
        ),
        ("B4240V", "Bluefield_BMC", "BlueField-3 DPU", None),
        ("B4240V", "Bluefield_BMC", "BlueField-2 DPU", None),
        ("", "OtherChassis", "B4240", None),
        ("B4240V-other", "Card1", " ", None),
        ("BlueField 2 / BlueField 3", "Card1", "N/A", None),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: Some(product),
                system_part_number: None,
                chassis: &[ChassisInventory {
                    id: chassis_id,
                    model: Some(model),
                    part_number: None,
                }],
            }
            .identify(&BlueFieldBmcRules::default()),
            expected,
            "ServiceRoot.Product={product:?}, {chassis_id}.Model={model:?}"
        );
    }
}

#[derive(Debug, serde::Deserialize, serde::Serialize)]
struct Config {
    #[serde(default)]
    bluefield_bmc_rules: BlueFieldBmcRules,
}

#[test]
fn site_rules_round_trip_and_override_only_declared_sources() {
    use BlueFieldGeneration::{BlueField2, BlueField3, BlueField4};

    let config: Config = toml::from_str(r#"
        [[bluefield_bmc_rules]]
        id = "site-oem-card"
        generation = "bluefield4"
        conditions = [{sources=["system_part_number", "chassis_part_number"], patterns=[{exact="OEM-X"}, {prefix="900-9D3B6"}]}]

        [[bluefield_bmc_rules]]
        id = "later-overlapping-card"
        generation = "bluefield2"
        conditions = [{sources=["system_part_number"], patterns=[{contains="900-"}]}]
    "#).unwrap();
    let saved: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(saved.bluefield_bmc_rules, config.bluefield_bmc_rules);

    for (product, system_part, chassis_id, chassis_part, expected) in [
        (Some("OEM-X"), None, "Card1", None, None),
        (None, Some(" oem-x "), "Card1", None, Some(BlueField4)),
        (None, None, "Bluefield_BMC", Some("OEM-X"), Some(BlueField4)),
        (None, None, "OtherChassis", Some("OEM-X"), None),
        (
            Some("BlueField-3 DPU"),
            Some("900-9D3B6-00CV-AA0"),
            "Card1",
            None,
            Some(BlueField4),
        ),
        (
            None,
            Some("MBF2H332A-AEEOT"),
            "Card1",
            None,
            Some(BlueField2),
        ),
        (
            Some("BlueField-3 DPU"),
            None,
            "Card1",
            None,
            Some(BlueField3),
        ),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: product,
                system_part_number: system_part,
                chassis: &[ChassisInventory {
                    id: chassis_id,
                    model: None,
                    part_number: chassis_part
                }],
            }
            .identify(&saved.bluefield_bmc_rules),
            expected,
            "Product={product:?}, System.PartNumber={system_part:?}, {chassis_id}.PartNumber={chassis_part:?}",
        );
    }
}

#[test]
fn configured_unknown_excludes_only_the_complete_combination() {
    let config: Config = toml::from_str(r#"
        [[bluefield_bmc_rules]]
        id = "site-quarantine-revision"
        generation = "unknown"
        conditions = [
            {sources=["service_root_product", "chassis_model"], patterns=[{exact="BlueField-3 DPU"}]},
            {sources=["system_part_number"], patterns=[{prefix="BAD-REV"}]},
        ]
    "#).unwrap();
    let saved: Config = toml::from_str(&toml::to_string(&config).unwrap()).unwrap();
    assert_eq!(saved.bluefield_bmc_rules, config.bluefield_bmc_rules);
    for (model, system_part, expected) in [
        ("BlueField-3 DPU", Some("BAD-REV-A"), None),
        (
            "BlueField-3 DPU",
            Some("900-9D3B6-00CV-AA0"),
            Some(BlueFieldGeneration::BlueField3),
        ),
        (
            "B4240",
            Some("BAD-REV-A"),
            Some(BlueFieldGeneration::BlueField4),
        ),
    ] {
        assert_eq!(
            BmcInventory {
                service_root_product: None,
                system_part_number: system_part,
                chassis: &[ChassisInventory {
                    id: "Card1",
                    model: Some(model),
                    part_number: None
                }],
            }
            .identify(&saved.bluefield_bmc_rules),
            expected,
            "{model:?} / {system_part:?}"
        );
    }
}

#[test]
fn omitted_and_empty_site_rules_preserve_defaults() {
    let inventory = BmcInventory {
        service_root_product: Some("B4240"),
        system_part_number: None,
        chassis: &[] as &[ChassisInventory<'_>],
    };
    for input in ["", "bluefield_bmc_rules = []"] {
        let config: Config = toml::from_str(input).unwrap();
        assert_eq!(
            inventory.identify(&config.bluefield_bmc_rules),
            Some(BlueFieldGeneration::BlueField4)
        );
    }
}

#[test]
fn invalid_site_rule_shapes_and_values_fail_at_load_time() {
    for (rule, message) in [
        (
            r#"{conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}],generation="bluefield3"}"#,
            "missing field `id`",
        ),
        (
            r#"{id="",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}],generation="bluefield3"}"#,
            "nonempty ID",
        ),
        (
            r#"{id=" padded ",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}],generation="bluefield3"}"#,
            "nonempty ID",
        ),
        (
            r#"{id="site",generation="bluefield3"}"#,
            "missing field `conditions`",
        ),
        (
            r#"{id="site",conditions=[],generation="bluefield3"}"#,
            "at least one condition",
        ),
        (
            r#"{id="site",conditions=[{sources=[],patterns=[{exact="X"}]}],generation="bluefield3"}"#,
            "at least one source and pattern",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[]}],generation="bluefield3"}"#,
            "at least one source and pattern",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[{exact=" "}]}],generation="bluefield3"}"#,
            "blank pattern",
        ),
        (
            r#"{id="site",conditions=[{sources=["system_model"],patterns=[{exact="X"}]}],generation="bluefield3"}"#,
            "unknown variant",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}]}"#,
            "missing field `generation`",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}],generation="bluefield5"}"#,
            "did not match any variant",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}]}],generation="bluefield3",unexpected=true}"#,
            "unknown field `unexpected`",
        ),
        (
            r#"{id="site",conditions=[{sources=["chassis_model"],patterns=[{exact="X"}],unexpected=true}],generation="bluefield3"}"#,
            "unknown field `unexpected`",
        ),
    ] {
        let error =
            toml::from_str::<Config>(&format!("bluefield_bmc_rules = [{rule}]")).unwrap_err();
        assert!(error.to_string().contains(message), "{rule}: {error}");
    }
}

#[test]
fn rule_ids_cannot_repeat_or_shadow_builtin_ids() {
    for (first, second) in [
        ("site-card", "site-card"),
        ("site-card", "nvidia-bluefield3-model"),
    ] {
        let input = format!(
            r#"
            bluefield_bmc_rules = [
                {{id="{first}",generation="bluefield3",conditions=[{{sources=["chassis_model"],patterns=[{{exact="X"}}]}}]}},
                {{id="{second}",generation="unknown",conditions=[{{sources=["system_part_number"],patterns=[{{exact="Y"}}]}}]}},
            ]
        "#
        );
        let error = toml::from_str::<Config>(&input).unwrap_err();
        assert!(
            error
                .to_string()
                .contains(&format!("duplicate BlueField BMC rule ID {second:?}")),
            "{error}"
        );
    }
}
