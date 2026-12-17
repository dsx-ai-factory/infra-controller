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

use serde_json::{Map, Value, json};

use crate::json::json_patch;

const TPM_HIERARCHY: &str = "Tpm2Hierarchy";
const TPM_HIERARCHY_CLEAR: &str = "Clear";

/// A write of Clear stages a boot operation and leaves the active attribute alone.
pub(crate) fn stage_tpm_clear(attributes: &mut Map<String, Value>) -> Option<bool> {
    let clear = attributes.get(TPM_HIERARCHY)?.as_str() == Some(TPM_HIERARCHY_CLEAR);
    if clear {
        attributes.remove(TPM_HIERARCHY);
    }
    Some(clear)
}

pub(in crate::state) fn pending_tpm_clear_attributes() -> Value {
    json!({TPM_HIERARCHY: TPM_HIERARCHY_CLEAR})
}

pub(crate) fn apply_tpm_clear(overrides: &mut Value) {
    json_patch(overrides, json!({"Attributes": {TPM_HIERARCHY: "Enabled"}}));
}
