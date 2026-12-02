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
use std::num::NonZeroU16;

use rpc::forge;

/// Bytes the console client must swallow so they do not reach the BMC shell.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub(in crate::bmc) enum EscapeSeq {
    #[default]
    None,
    Single(u8),
    Pair {
        lead: u8,
        trailing: Vec<u8>,
    },
}

impl EscapeSeq {
    pub(in crate::bmc) fn pair(lead: u8, trailing: Vec<u8>) -> Result<Self, String> {
        if trailing.is_empty() {
            return Err("escape sequence trailing bytes must not be empty".to_string());
        }
        Ok(Self::Pair { lead, trailing })
    }

    pub(in crate::bmc) fn filter<'a>(
        &self,
        input: &'a [u8],
        prev_pending: bool,
    ) -> (Cow<'a, [u8]>, bool) {
        match self {
            Self::None => (Cow::Borrowed(input), false),
            Self::Single(esc) => filter_single_escape(*esc, input),
            Self::Pair { lead, trailing } => {
                filter_pair_escape(*lead, trailing, input, prev_pending)
            }
        }
    }
}

/// Commands to run when the shell answers the activation command with `trigger`.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::bmc) struct ConsoleFallback {
    trigger: Vec<u8>,
    commands: Vec<Vec<u8>>,
}

impl ConsoleFallback {
    pub(in crate::bmc) fn new(trigger: Vec<u8>, commands: Vec<Vec<u8>>) -> Result<Self, String> {
        if trigger.is_empty() {
            return Err("fallback trigger must not be empty".to_string());
        }
        if commands.is_empty() {
            return Err("fallback must contain at least one command".to_string());
        }
        if commands.iter().any(Vec::is_empty) {
            return Err("fallback commands must not be empty".to_string());
        }
        Ok(Self { trigger, commands })
    }

    pub(in crate::bmc) fn trigger(&self) -> &[u8] {
        &self.trigger
    }

    pub(in crate::bmc) fn commands(&self) -> impl ExactSizeIterator<Item = &[u8]> {
        self.commands.iter().map(Vec::as_slice)
    }
}

/// An SSH login that reaches the serial console through a BMC shell command.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::bmc) struct SshShellSpec {
    pub(in crate::bmc) port: NonZeroU16,
    pub(in crate::bmc) activate: Vec<u8>,
    pub(in crate::bmc) fallback: Option<ConsoleFallback>,
    pub(in crate::bmc) prompt: Vec<u8>,
    pub(in crate::bmc) escape_filter: EscapeSeq,
}

impl SshShellSpec {
    pub(in crate::bmc) fn new(
        port: NonZeroU16,
        activate: Vec<u8>,
        fallback: Option<ConsoleFallback>,
        prompt: Vec<u8>,
        escape_filter: EscapeSeq,
    ) -> Result<Self, String> {
        if activate.is_empty() {
            return Err("SSH shell activation command must not be empty".to_string());
        }
        if prompt.is_empty() {
            return Err("SSH shell prompt must not be empty".to_string());
        }
        Ok(Self {
            port,
            activate,
            fallback,
            prompt,
            escape_filter,
        })
    }
}

/// How the console client reaches a BMC's serial console.
#[derive(Clone, Debug, Eq, PartialEq)]
pub(in crate::bmc) enum ConsoleSpec {
    SshShell(SshShellSpec),
    SshDirect {
        port: NonZeroU16,
    },
    IpmiSol {
        port: NonZeroU16,
        escape_filter: EscapeSeq,
    },
    None {
        reason: String,
    },
}

impl TryFrom<forge::ConsoleSpec> for ConsoleSpec {
    type Error = String;

    fn try_from(spec: forge::ConsoleSpec) -> Result<Self, Self::Error> {
        let transport = spec
            .transport
            .ok_or_else(|| "console_spec is missing transport".to_string())?;
        match transport {
            forge::console_spec::Transport::SshShell(shell) => {
                let port = proto_nonzero_port(shell.port, "ssh_shell")?;
                let fallback = shell
                    .fallback
                    .map(|fallback| ConsoleFallback::new(fallback.trigger, fallback.commands))
                    .transpose()
                    .map_err(|error| format!("invalid ssh_shell fallback: {error}"))?;
                let escape_filter = escape_seq_from_proto(shell.escape_filter)?;
                Ok(Self::SshShell(
                    SshShellSpec::new(port, shell.activate, fallback, shell.prompt, escape_filter)
                        .map_err(|error| format!("invalid ssh_shell console_spec: {error}"))?,
                ))
            }
            forge::console_spec::Transport::SshDirect(direct) => Ok(Self::SshDirect {
                port: proto_nonzero_port(direct.port, "ssh_direct")?,
            }),
            forge::console_spec::Transport::IpmiSol(ipmi) => Ok(Self::IpmiSol {
                port: proto_nonzero_port(ipmi.port, "ipmi_sol")?,
                escape_filter: escape_seq_from_proto(ipmi.escape_filter)?,
            }),
            forge::console_spec::Transport::None(none) => Ok(Self::None {
                reason: none.reason,
            }),
        }
    }
}

fn proto_nonzero_port(port: u32, kind: &str) -> Result<NonZeroU16, String> {
    let port = u16::try_from(port)
        .map_err(|_| format!("invalid {kind} console_spec port {port}: out of u16 range"))?;
    NonZeroU16::new(port)
        .ok_or_else(|| format!("invalid {kind} console_spec port: must be nonzero"))
}

fn escape_seq_from_proto(
    escape: Option<forge::ConsoleEscapeSequence>,
) -> Result<EscapeSeq, String> {
    let Some(escape) = escape else {
        return Ok(EscapeSeq::None);
    };
    let sequence = escape
        .sequence
        .ok_or_else(|| "console_spec escape_filter is missing sequence".to_string())?;
    match sequence {
        forge::console_escape_sequence::Sequence::Single(byte) => {
            let byte = u8::try_from(byte)
                .map_err(|_| format!("invalid single escape byte {byte}: out of u8 range"))?;
            Ok(EscapeSeq::Single(byte))
        }
        forge::console_escape_sequence::Sequence::Pair(pair) => {
            let lead = u8::try_from(pair.lead).map_err(|_| {
                format!(
                    "invalid pair escape lead byte {}: out of u8 range",
                    pair.lead
                )
            })?;
            EscapeSeq::pair(lead, pair.trailing)
                .map_err(|error| format!("invalid pair escape sequence: {error}"))
        }
    }
}

pub(in crate::bmc) fn filter_single_escape(esc: u8, input: &[u8]) -> (Cow<'_, [u8]>, bool) {
    // fast path: don't allocate if the whole string is clean.
    if !input.contains(&esc) {
        return (Cow::Borrowed(input), false);
    }
    // allocate once and filter
    let mut buf = Vec::with_capacity(input.len());
    for b in input {
        if *b != esc {
            buf.push(*b);
        }
    }
    (Cow::Owned(buf), false)
}

pub(in crate::bmc) fn filter_pair_escape<'a>(
    lead: u8,
    trail: &[u8],
    input: &'a [u8],
    mut prev_pending: bool,
) -> (Cow<'a, [u8]>, bool) {
    // Helper to lazily get &mut Vec<u8>
    fn get_buf<'b>(out: &'b mut Option<Vec<u8>>, input: &[u8], idx: usize) -> &'b mut Vec<u8> {
        out.get_or_insert_with(|| {
            let mut v = Vec::with_capacity(input.len());
            v.extend_from_slice(&input[..idx]);
            v
        })
    }

    let mut out: Option<Vec<u8>> = None;
    let mut i = 0;

    // handle pending from previous slice
    if prev_pending {
        if let Some(b0) = input.first() {
            if trail.contains(b0) {
                // drop sequence
                get_buf(&mut out, input, 0);
                i = 1;
            } else {
                // false alarm: emit the lead
                let buf = get_buf(&mut out, input, 0);
                buf.push(lead);
            }
        } else {
            return (Cow::Borrowed(input), true);
        }
        prev_pending = false;
    }

    while i < input.len() {
        // catch new adjacent escape windows in output
        if let Some(buf) = &mut out {
            // if this byte would create a lead+trail pair in the filtered output, drop it
            if trail.contains(&input[i]) && buf.last() == Some(&lead) {
                prev_pending = true;
                i += 1;
                continue;
            }
        }
        let b = input[i];
        if b == lead {
            if i + 1 < input.len() {
                if trail.contains(&input[i + 1]) {
                    // matched: drop both
                    get_buf(&mut out, input, i);
                    i += 2;
                    continue;
                } else {
                    // not an escape: emit lead
                    let buf = get_buf(&mut out, input, i);
                    buf.push(b);
                    i += 1;
                    continue;
                }
            } else {
                // lead at end: defer
                get_buf(&mut out, input, i);
                prev_pending = true;
                break;
            }
        }
        // normal byte
        if let Some(buf) = &mut out {
            buf.push(b);
        }
        i += 1;
    }

    if let Some(buf) = out {
        (Cow::Owned(buf), prev_pending)
    } else {
        (Cow::Borrowed(input), false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proto_console_spec_decodes_valid_variants_and_rejects_malformed() {
        let ssh_shell = ConsoleSpec::try_from(forge::ConsoleSpec {
            transport: Some(forge::console_spec::Transport::SshShell(
                forge::SshShellConsoleSpec {
                    port: 22,
                    activate: b"console kill 1\nconsole 1".to_vec(),
                    fallback: Some(forge::ConsoleFallback {
                        trigger: b"extraneous arguments".to_vec(),
                        commands: vec![b"console kill".to_vec(), b"console start".to_vec()],
                    }),
                    prompt: b"\nsystem>".to_vec(),
                    escape_filter: Some(forge::ConsoleEscapeSequence {
                        sequence: Some(forge::console_escape_sequence::Sequence::Pair(
                            forge::ConsoleEscapePair {
                                lead: 0x1b,
                                trailing: vec![0x28],
                            },
                        )),
                    }),
                },
            )),
        })
        .expect("valid ssh_shell decodes");
        let ConsoleSpec::SshShell(shell) = ssh_shell else {
            panic!("expected SshShell");
        };
        assert_eq!(shell.port.get(), 22);
        assert_eq!(shell.activate.as_slice(), b"console kill 1\nconsole 1");
        assert_eq!(
            shell
                .fallback
                .as_ref()
                .expect("fallback")
                .commands()
                .collect::<Vec<_>>(),
            vec![b"console kill".as_slice(), b"console start".as_slice()]
        );

        let ssh_direct = ConsoleSpec::try_from(forge::ConsoleSpec {
            transport: Some(forge::console_spec::Transport::SshDirect(
                forge::SshDirectConsoleSpec { port: 2200 },
            )),
        })
        .expect("valid ssh_direct decodes");
        assert_eq!(
            ssh_direct,
            ConsoleSpec::SshDirect {
                port: NonZeroU16::new(2200).unwrap(),
            }
        );

        let ipmi_sol = ConsoleSpec::try_from(forge::ConsoleSpec {
            transport: Some(forge::console_spec::Transport::IpmiSol(
                forge::IpmiSolConsoleSpec {
                    port: 623,
                    escape_filter: Some(forge::ConsoleEscapeSequence {
                        sequence: Some(forge::console_escape_sequence::Sequence::Single(0x1c)),
                    }),
                },
            )),
        })
        .expect("valid ipmi_sol decodes");
        assert_eq!(
            ipmi_sol,
            ConsoleSpec::IpmiSol {
                port: NonZeroU16::new(623).unwrap(),
                escape_filter: EscapeSeq::Single(0x1c),
            }
        );

        let none = ConsoleSpec::try_from(forge::ConsoleSpec {
            transport: Some(forge::console_spec::Transport::None(forge::NoConsoleSpec {
                reason: "unsupported".to_string(),
            })),
        })
        .expect("valid none decodes");
        assert_eq!(
            none,
            ConsoleSpec::None {
                reason: "unsupported".to_string(),
            }
        );

        for invalid in [
            forge::ConsoleSpec { transport: None },
            forge::ConsoleSpec {
                transport: Some(forge::console_spec::Transport::SshDirect(
                    forge::SshDirectConsoleSpec { port: 0 },
                )),
            },
            forge::ConsoleSpec {
                transport: Some(forge::console_spec::Transport::SshDirect(
                    forge::SshDirectConsoleSpec { port: 70_000 },
                )),
            },
            forge::ConsoleSpec {
                transport: Some(forge::console_spec::Transport::SshShell(
                    forge::SshShellConsoleSpec {
                        port: 22,
                        activate: vec![],
                        fallback: None,
                        prompt: b">".to_vec(),
                        escape_filter: None,
                    },
                )),
            },
            forge::ConsoleSpec {
                transport: Some(forge::console_spec::Transport::IpmiSol(
                    forge::IpmiSolConsoleSpec {
                        port: 623,
                        escape_filter: Some(forge::ConsoleEscapeSequence {
                            sequence: Some(forge::console_escape_sequence::Sequence::Single(256)),
                        }),
                    },
                )),
            },
        ] {
            assert!(ConsoleSpec::try_from(invalid).is_err());
        }
    }
}
