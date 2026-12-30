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

//! Built-in rules for identifying BlueField generations by model name and part number.

use super::{
    BlueFieldGeneration, BlueFieldGenerationRule, GenerationSource, InventoryCondition, RuleOutcome,
};
use crate::hw::{
    lenovo_thinksystem_sr650_v4, lenovo_thinksystem_sr675_v3, nvidia_bluefield_2,
    nvidia_bluefield_3, nvidia_bluefield_4,
};

const BF2_MODEL: InventoryCondition = InventoryCondition {
    sources: &[
        GenerationSource::ServiceRootProduct,
        GenerationSource::ChassisModel,
    ],
    patterns: nvidia_bluefield_2::MODEL_NAMES,
};

const BF3_MODEL: InventoryCondition = InventoryCondition {
    sources: &[
        GenerationSource::ServiceRootProduct,
        GenerationSource::ChassisModel,
    ],
    patterns: nvidia_bluefield_3::MODEL_NAMES,
};

const BF4_MODEL: InventoryCondition = InventoryCondition {
    sources: &[
        GenerationSource::ServiceRootProduct,
        GenerationSource::ChassisModel,
    ],
    patterns: nvidia_bluefield_4::BMC_MODEL_NAMES,
};

pub(super) static DEFAULT_BLUEFIELD_GENERATION_RULES: &[BlueFieldGenerationRule] = &[
    // Preserve rejection of contradictory card models before trying part numbers.
    BlueFieldGenerationRule {
        conditions: &[BF2_MODEL, BF3_MODEL],
        outcome: RuleOutcome::Unknown,
    },
    BlueFieldGenerationRule {
        conditions: &[BF2_MODEL, BF4_MODEL],
        outcome: RuleOutcome::Unknown,
    },
    BlueFieldGenerationRule {
        conditions: &[BF3_MODEL, BF4_MODEL],
        outcome: RuleOutcome::Unknown,
    },
    BlueFieldGenerationRule {
        conditions: &[BF2_MODEL],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField2),
    },
    BlueFieldGenerationRule {
        conditions: &[BF3_MODEL],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
    },
    BlueFieldGenerationRule {
        conditions: &[BF4_MODEL],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField4),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: nvidia_bluefield_2::DPU_PART_NUMBERS,
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField2),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: nvidia_bluefield_3::DPU_PART_NUMBERS,
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: &[
                lenovo_thinksystem_sr675_v3::BLUEFIELD3_DPU_PART_NUMBER,
                lenovo_thinksystem_sr650_v4::BLUEFIELD3_DPU_PART_NUMBER,
            ],
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: nvidia_bluefield_3::SUPERNIC_9D3B4_PART_NUMBERS,
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: nvidia_bluefield_3::SUPERNIC_PART_NUMBERS,
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField3),
    },
    BlueFieldGenerationRule {
        conditions: &[InventoryCondition {
            sources: &[
                GenerationSource::SystemPartNumber,
                GenerationSource::ChassisPartNumber,
            ],
            patterns: nvidia_bluefield_4::DPU_PART_NUMBERS,
        }],
        outcome: RuleOutcome::Generation(BlueFieldGeneration::BlueField4),
    },
];
