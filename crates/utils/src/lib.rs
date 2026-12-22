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
use std::collections::{BTreeMap, HashMap};
use std::hash::Hash;

use serde::{Serialize, Serializer};

pub mod arch;
pub mod cmd;
pub mod config;
pub mod duration;
mod host_port_pair;
mod listen_addr;
pub mod managed_loop;
pub mod memory_device_group;
pub mod metrics;
pub mod none_if_empty;
pub mod periodic_timer;
pub mod redfish;
pub mod reloading;
#[cfg(feature = "shutdown-handler")]
pub mod shutdown_handler;
pub mod sku;
#[cfg(feature = "test-support")]
pub mod test_support;

pub use host_port_pair::{HostPortPair, HostPortParseError};
pub use listen_addr::{ListenAddr, ParseListenAddrError};
pub const DEFAULT_DPU_DMI_BOARD_SERIAL_NUMBER: &str = "Unspecified Base Board Serial Number";
pub const DEFAULT_DPU_DMI_CHASSIS_SERIAL_NUMBER: &str = "Unspecified Chassis Board Serial Number";
pub const DEFAULT_DMI_SYSTEM_MANUFACTURER: &str = "Unspecified System Manufacturer";
pub const DEFAULT_DMI_SYSTEM_MODEL: &str = "Unspecified Model";
pub const BF2_PRODUCT_NAME: &str = "BlueField SoC";
pub const BF3_PRODUCT_NAME: &str = "BlueField-3 SmartNIC Main Card";
pub const SCOUT_FIRMWARE_SCRIPTS_DIR: &str = "/opt/carbide/scout-firmware-scripts";

/// Recognizes BF4 VPD part numbers consistently in discovery reports and agent hardware snapshots.
///
/// # Arguments
///
/// * `part_number` - VPD part number matched against the `900-9D4B4` and `900-9D4A4` prefixes,
///   ignoring ASCII case. Empty values or values with leading whitespace do not match.
pub fn is_bf4_dpu_part_number(part_number: &str) -> bool {
    let normalized = part_number.to_ascii_lowercase();
    normalized.starts_with("900-9d4b4") || normalized.starts_with("900-9d4a4")
}

/// Recognizes BF4 from VPD or DMI so Core and the agent apply the same PF acquisition requirement.
/// DMI matches a `B4` prefix after trimming leading whitespace or a `BlueField-4`
/// substring, ignoring ASCII case.
///
/// # Arguments
///
/// * `part_number` - VPD value checked by `is_bf4_dpu_part_number`. Empty values leave only
///   DMI evidence.
/// * `product_name` - DMI product checked for a `B4` prefix after trimming leading whitespace
///   or a `BlueField-4` substring, ignoring ASCII case. Empty values leave only VPD evidence.
pub fn is_bf4_dpu(part_number: &str, product_name: &str) -> bool {
    let product = product_name.to_ascii_uppercase();
    // Match B4 only at the product prefix so incidental text cannot impose BF4 PF
    // acquisition or admission on legacy DPUs without DPF.
    is_bf4_dpu_part_number(part_number)
        || product.trim_start().starts_with("B4")
        || product.contains("BLUEFIELD-4")
}

/// Upper bound on a memory device group's device count accepted from any boundary (RPC,
/// stored/deserialized form, etc). Far beyond any real DIMM slot count (even the largest
/// multi-socket servers top out in the low hundreds), so this only exists to keep memory device
/// group expansion from allocating an unbounded number of devices for a malicious or corrupted
/// count.
///
/// Defined here (rather than in `carbide-api-model`, where it's consumed) so that
/// `carbide-rpc` can use the same value without depending on `carbide-api-model`, which is only
/// an optional dependency of `carbide-rpc` behind the `model` feature.
pub const MAX_MEMORY_DEVICE_COUNT: u32 = 8192;

// ordered_map is used with serde to take a HashMap and always serialize it in key sorted order
pub fn ordered_map<S, K: Ord + Serialize, V: Serialize>(
    value: &HashMap<K, V>,
    serializer: S,
) -> Result<S::Ok, S::Error>
where
    S: Serializer,
{
    let ordered: BTreeMap<_, _> = value.iter().collect();
    ordered.serialize(serializer)
}

pub fn has_duplicates<T>(iter: T) -> bool
where
    T: IntoIterator,
    T::Item: Eq + Hash,
{
    let mut uniq = std::collections::HashSet::new();
    !iter.into_iter().all(move |x| uniq.insert(x))
}

/// Converts a `Vec<T>` of any type `T` that is convertible to a type `R`
/// into a `Vec<R>`.
pub fn try_convert_vec<T, R, E>(source: Vec<T>) -> Result<Vec<R>, E>
where
    R: TryFrom<T, Error = E>,
{
    source.into_iter().map(R::try_from).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_has_duplicates() {
        assert!(!has_duplicates(vec![
            "1".to_string(),
            "2".to_string(),
            "3".to_string(),
            "4".to_string()
        ]));
        assert!(has_duplicates(vec![
            "1".to_string(),
            "2".to_string(),
            "3".to_string(),
            "2".to_string(),
            "4".to_string()
        ]));
        assert!(!has_duplicates(vec![1, 2, 3, 4, 5]));
        assert!(has_duplicates(vec![1, 2, 3, 4, 5, 1]));

        let v1 = vec!["1", "3"];
        // call  has_duplicates using ref
        println!("{}", has_duplicates(&v1));
        assert_eq!(v1.len(), 2);
    }
}
