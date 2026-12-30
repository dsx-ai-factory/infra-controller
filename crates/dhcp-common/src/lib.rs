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
use std::fmt::Display;
use std::str::FromStr;

#[derive(Debug, PartialEq, Eq, Copy, Clone)]
pub enum MachineArchitecture {
    BiosX86,
    EfiX64,
    Arm64,
    Unknown,
}

// DHCP Option 60 vendor-class-identifier
#[derive(Debug, Clone)]
pub struct VendorClass {
    pub id: String,
    pub arch: MachineArchitecture,
}

#[derive(Debug)]
pub enum VendorClassParseError {}

impl FromStr for MachineArchitecture {
    type Err = VendorClassParseError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            // When a DPU (and presumably other hardware) has an OS
            // the vendor class no longer is a UEFI vendor
            "aarch64" => Ok(MachineArchitecture::Arm64),
            _ => {
                match s.parse() {
                    // This is base 10 represented by the long vendor class
                    Ok(0) => Ok(MachineArchitecture::BiosX86),
                    Ok(7) => Ok(MachineArchitecture::EfiX64),
                    Ok(11) => Ok(MachineArchitecture::Arm64),
                    Ok(16) => Ok(MachineArchitecture::EfiX64), // HTTP version
                    Ok(19) => Ok(MachineArchitecture::Arm64),  // HTTP version
                    Ok(_) => Ok(MachineArchitecture::Unknown), // Unknown
                    Err(_) => Ok(MachineArchitecture::Unknown), // No Errors, we always vend ips
                }
            }
        }
    }
}

impl Display for VendorClass {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{} ({})",
            self.arch,
            if self.is_netboot() {
                "netboot"
            } else {
                "basic"
            }
        )
    }
}

impl Display for MachineArchitecture {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}",
            match self {
                Self::Arm64 => "ARM 64-bit UEFI",
                Self::EfiX64 => "x64 UEFI",
                Self::BiosX86 => "x86 BIOS",
                Self::Unknown => "Unknown",
            }
        )
    }
}

fn split_exact_fields<const N: usize>(input: &str, separator: char) -> Option<[&str; N]> {
    let mut parts = input.split(separator);
    let mut fields = [""; N];
    for field in &mut fields {
        *field = parts.next()?;
    }
    parts.next().is_none().then_some(fields)
}

/// A colon selects the five-field firmware form, with the ID first and architecture third.
/// The OS form has an ID and architecture separated by one literal space. Empty fields count.
/// Known bare client IDs select a fixed architecture. Other unrecognized input is kept in
/// the fallback ID.
impl FromStr for VendorClass {
    type Err = VendorClassParseError;

    fn from_str(vendor_class: &str) -> Result<Self, Self::Err> {
        let fields = if vendor_class.contains(':') {
            split_exact_fields(vendor_class, ':').map(|[id, _, arch, _, _]| [id, arch])
        } else {
            split_exact_fields(vendor_class, ' ')
        };
        if let Some([id, arch]) = fields {
            return Ok(Self {
                id: id.to_owned(),
                arch: arch.parse()?,
            });
        }

        match vendor_class {
            // BF2Client is older BF2 cards, PXEClient without colon is iPxe response
            vc @ ("NVIDIA/BF/OOB" | "BF2Client" | "PXEClient" | "NVIDIA/BF/BMC") => {
                Ok(VendorClass {
                    id: vc.to_string(),
                    arch: MachineArchitecture::Arm64,
                })
            }
            // x86 DELL BMC OR x86 HP iLo BMC
            vc @ ("iDRAC" | "CPQRIB3") => Ok(VendorClass {
                id: vc.to_string(),
                arch: MachineArchitecture::EfiX64,
            }),
            vc => Ok(VendorClass {
                id: format!("unknown: '{vc}'"),
                arch: MachineArchitecture::Unknown,
            }),
        }
    }
}

impl VendorClass {
    // Currently only HTTPClient vendor class uses HTTP netboot
    pub fn is_netboot(&self) -> bool {
        self.id == "HTTPClient"
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{Case, check_cases, value_scenarios};

    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct ParsedVendorClass {
        id: String,
        arch: MachineArchitecture,
        netboot: bool,
    }

    impl ParsedVendorClass {
        fn new(id: &str, arch: MachineArchitecture, netboot: bool) -> Self {
            Self {
                id: id.to_string(),
                arch,
                netboot,
            }
        }

        fn of(vc: VendorClass) -> Self {
            Self {
                netboot: vc.is_netboot(),
                id: vc.id,
                arch: vc.arch,
            }
        }
    }

    /// DHCPv4 replies use a nonempty ID for option 60. Architecture and netboot
    /// status determine the default boot file. Both frontends use this parser.
    #[test]
    fn parses_vendor_classes() {
        check_cases(
            [
                Case {
                    scenario: "x64 UEFI PXEClient",
                    input: "PXEClient:Arch:00007:UNDI:003000",
                    expect: Yields(ParsedVendorClass::new(
                        "PXEClient",
                        MachineArchitecture::EfiX64,
                        false,
                    )),
                },
                Case {
                    scenario: "Dell iDRAC BMC (x64)",
                    input: "iDRAC",
                    expect: Yields(ParsedVendorClass::new(
                        "iDRAC",
                        MachineArchitecture::EfiX64,
                        false,
                    )),
                },
                Case {
                    scenario: "bare PXEClient iPXE response (arm)",
                    input: "PXEClient",
                    expect: Yields(ParsedVendorClass::new(
                        "PXEClient",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "OS-form aarch64 DPU",
                    input: "nvidia-bluefield-dpu aarch64",
                    expect: Yields(ParsedVendorClass::new(
                        "nvidia-bluefield-dpu",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "legacy BF2 card",
                    input: "BF2Client",
                    expect: Yields(ParsedVendorClass::new(
                        "BF2Client",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "ARM UEFI PXEClient (not netboot)",
                    input: "PXEClient:Arch:00011:UNDI:003000",
                    expect: Yields(ParsedVendorClass::new(
                        "PXEClient",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "ARM UEFI HTTPClient netboot",
                    input: "HTTPClient:Arch:00011:UNDI:003000",
                    expect: Yields(ParsedVendorClass::new(
                        "HTTPClient",
                        MachineArchitecture::Arm64,
                        true,
                    )),
                },
                Case {
                    scenario: "five colon fields take precedence over a space",
                    input: "HTTPClient::00016::003001 aarch64",
                    expect: Yields(ParsedVendorClass::new(
                        "HTTPClient",
                        MachineArchitecture::EfiX64,
                        true,
                    )),
                },
                Case {
                    scenario: "BlueField out-of-band client",
                    input: "NVIDIA/BF/OOB",
                    expect: Yields(ParsedVendorClass::new(
                        "NVIDIA/BF/OOB",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "BlueField BMC client",
                    input: "NVIDIA/BF/BMC",
                    expect: Yields(ParsedVendorClass::new(
                        "NVIDIA/BF/BMC",
                        MachineArchitecture::Arm64,
                        false,
                    )),
                },
                Case {
                    scenario: "HP iLO BMC",
                    input: "CPQRIB3",
                    expect: Yields(ParsedVendorClass::new(
                        "CPQRIB3",
                        MachineArchitecture::EfiX64,
                        false,
                    )),
                },
                Case {
                    scenario: "one missing colon field",
                    input: "PXEClient:Arch:00007:UNDI",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: 'PXEClient:Arch:00007:UNDI'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
                Case {
                    scenario: "extra colon field prevents a space-form fallback",
                    input: "HTTPClient:Arch:00016:UNDI:003001: aarch64",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: 'HTTPClient:Arch:00016:UNDI:003001: aarch64'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
                Case {
                    scenario: "extra literal space",
                    input: "nvidia  aarch64",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: 'nvidia  aarch64'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
                Case {
                    scenario: "extra nonempty space field",
                    input: "nvidia bluefield dpu",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: 'nvidia bluefield dpu'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
                Case {
                    scenario: "empty ID before an architecture",
                    input: " 00007",
                    expect: Yields(ParsedVendorClass::new(
                        "",
                        MachineArchitecture::EfiX64,
                        false,
                    )),
                },
                Case {
                    scenario: "empty architecture after HTTPClient",
                    input: "HTTPClient ",
                    expect: Yields(ParsedVendorClass::new(
                        "HTTPClient",
                        MachineArchitecture::Unknown,
                        true,
                    )),
                },
                Case {
                    scenario: "tab is part of the original input",
                    input: "\tnvidia",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: '\tnvidia'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
                Case {
                    scenario: "unknown bare client",
                    input: "UnknownClient",
                    expect: Yields(ParsedVendorClass::new(
                        "unknown: 'UnknownClient'",
                        MachineArchitecture::Unknown,
                        false,
                    )),
                },
            ],
            |input| {
                input
                    .parse::<VendorClass>()
                    .map(ParsedVendorClass::of)
                    .map_err(|_| "parse failed")
            },
        );
    }

    /// `VendorClass` adds the netboot mode to the architecture label. The
    /// architecture table below owns each label, so these rows only pin the
    /// `basic` and `netboot` suffixes.
    #[test]
    fn formats_vendor_class_display() {
        value_scenarios!(run = |input: &str| input.parse::<VendorClass>().unwrap().to_string();
            "basic clients" {
                "PXEClient:Arch:00000:UNDI:003000" => "x86 BIOS (basic)".to_string(),
            }

            "netboot clients" {
                "HTTPClient:Arch:00011:UNDI:003000" => "ARM 64-bit UEFI (netboot)".to_string(),
            }
        );
    }

    /// `MachineArchitecture::from_str` maps DHCP option-93 architecture codes (base
    /// 10, as the long vendor class spells them) to an architecture. It never errors
    /// -- an unrecognized or non-numeric code resolves to `Unknown` so we still vend
    /// an address. Exercised directly here rather than only through `VendorClass`.
    #[test]
    fn maps_architecture_codes() {
        value_scenarios!(run = |input: &str| MachineArchitecture::from_str(input).unwrap();
            "x86 BIOS" {
                "00000" => MachineArchitecture::BiosX86,
            }

            "x64 UEFI" {
                "00007" => MachineArchitecture::EfiX64,
                "00016" => MachineArchitecture::EfiX64,
            }

            "ARM 64-bit" {
                "00011" => MachineArchitecture::Arm64,
                "00019" => MachineArchitecture::Arm64,
                "aarch64" => MachineArchitecture::Arm64,
            }

            "unknown" {
                "00042" => MachineArchitecture::Unknown,
                "not-a-number" => MachineArchitecture::Unknown,
            }
        );
    }

    /// The `MachineArchitecture` `Display` strings, which the `VendorClass` `Display`
    /// is built from.
    #[test]
    fn formats_architecture_display() {
        value_scenarios!(run = |arch: MachineArchitecture| arch.to_string();
            "architecture labels" {
                MachineArchitecture::Arm64 => "ARM 64-bit UEFI".to_string(),
                MachineArchitecture::EfiX64 => "x64 UEFI".to_string(),
                MachineArchitecture::BiosX86 => "x86 BIOS".to_string(),
                MachineArchitecture::Unknown => "Unknown".to_string(),
            }
        );
    }
}
