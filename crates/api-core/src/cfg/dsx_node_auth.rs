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

use std::fmt;
use std::path::PathBuf;
use std::str::FromStr;

use carbide_authn::spiffe_id::{SpiffeId, SpiffeIdError};
use itertools::Itertools;
use serde::{Deserialize, Serialize};
use url::Url;

use super::file::NODE_AUTH_MAX_TOKEN_TTL_SEC;

/// The text a [`DsxSubjectTemplate`] uses in place of the DPU serial.
const SERIAL_PLACEHOLDER: &str = "{serial}";

/// DPF's bound on the length of a normalized DPU serial, in bytes.
const MAX_SERIAL_LEN: usize = 64;

/// The lifetime DPF gives every DPU service token, in seconds
/// (`EntryJWTSVIDTTL` in DPF v30.0.0). The token exchange keeps `iat` and
/// `exp`, so this is the `exp - iat` of every token a DPU presents.
const DPF_TOKEN_TTL_SEC: u32 = 120;

/// DSX workload-token authentication for DPUs deployed through DPF. Loaded
/// from `[node_auth.dsx]`; every setting is read at startup.
///
/// A DPU service presents the token its workload-identity sidecar obtained for
/// it. The API verifies that token against the keys the issuer publishes and
/// takes the DPU's serial from the token subject, so the caller is identified
/// without a credential issued by NICo.
///
/// The `aud` claim is always `nico-api`, the audience node-auth tokens use; it
/// has no setting.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DsxNodeAuthConfig {
    /// Accepts DSX workload tokens as DPU identity. Off by default. The other
    /// fields are required only when this is `true`, but `jwks_url` and
    /// `subjects` must be well formed whenever they are set.
    #[serde(default)]
    pub enabled: bool,
    /// The `iss` claim every accepted token must carry, compared byte for
    /// byte. Required when enabled.
    #[serde(default)]
    pub issuer: String,
    /// HTTPS URL of the JWKS document holding the issuer's signing keys.
    /// Required when enabled.
    #[serde(default)]
    pub jwks_url: Option<Url>,
    /// PEM bundle of the only certificate authorities trusted to sign the
    /// `jwks_url` server certificate. Unset trusts the platform's roots. The
    /// file is read at startup and again on every JWKS read, so a rotated
    /// bundle takes effect without a restart.
    #[serde(default)]
    pub jwks_root_ca: Option<PathBuf>,
    /// The token subjects accepted as a DPU. At least one is required when
    /// enabled, and a subject may be listed only once.
    #[serde(default)]
    pub subjects: Vec<DsxSubjectTemplate>,
    /// Longest accepted token lifetime, in seconds: the bound on both
    /// `exp - iat` and how far `exp` may lie in the future. From 120, the
    /// lifetime DPF gives its tokens, through 86400.
    #[serde(default = "default_max_token_ttl_sec")]
    pub max_token_ttl_sec: u32,
}

fn default_max_token_ttl_sec() -> u32 {
    900
}

impl Default for DsxNodeAuthConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            issuer: String::new(),
            jwks_url: None,
            jwks_root_ca: None,
            subjects: Vec::new(),
            max_token_ttl_sec: default_max_token_ttl_sec(),
        }
    }
}

impl DsxNodeAuthConfig {
    /// Checks that an enabled section is complete and usable. A disabled
    /// section may be incomplete, so a site can stage its values before
    /// turning the feature on, but a `jwks_url` that is set is checked either
    /// way.
    pub(super) fn validate(&self) -> eyre::Result<()> {
        if let Some(jwks_url) = &self.jwks_url {
            // The keys decide which tokens are trusted, so they must arrive
            // over an authenticated channel.
            if jwks_url.scheme() != "https" || jwks_url.host_str().is_none() {
                return Err(eyre::eyre!(
                    "[node_auth.dsx] jwks_url must be an https URL with a host"
                ));
            }
            // The effective configuration is displayed to operators.
            if !jwks_url.username().is_empty() || jwks_url.password().is_some() {
                return Err(eyre::eyre!(
                    "[node_auth.dsx] jwks_url must not contain credentials"
                ));
            }
        }
        if !self.enabled {
            return Ok(());
        }
        if self.issuer.is_empty() {
            return Err(eyre::eyre!(
                "[node_auth.dsx] issuer must be set when enabled = true"
            ));
        }
        // The claim is compared byte for byte, so stray whitespace would
        // reject every token while looking correct in the file.
        if self.issuer.trim() != self.issuer {
            return Err(eyre::eyre!(
                "[node_auth.dsx] issuer must not begin or end with whitespace"
            ));
        }
        self.required_jwks_url()?;
        if self.subjects.is_empty() {
            return Err(eyre::eyre!(
                "[node_auth.dsx] subjects must list at least one subject when enabled = true"
            ));
        }
        if let Some(duplicate) = self.subjects.iter().duplicates().next() {
            return Err(eyre::eyre!(
                "[node_auth.dsx] subjects lists {duplicate} more than once"
            ));
        }
        // A bound below the lifetime DPF gives its tokens passes startup and
        // then rejects every token a DPU presents, with nothing naming the
        // setting.
        if self.max_token_ttl_sec < DPF_TOKEN_TTL_SEC {
            return Err(eyre::eyre!(
                "[node_auth.dsx] max_token_ttl_sec {} is below the {DPF_TOKEN_TTL_SEC} s lifetime \
                 DPF gives DPU service tokens, so every token would be rejected",
                self.max_token_ttl_sec
            ));
        }
        if self.max_token_ttl_sec > NODE_AUTH_MAX_TOKEN_TTL_SEC {
            return Err(eyre::eyre!(
                "[node_auth.dsx] max_token_ttl_sec {} exceeds maximum {NODE_AUTH_MAX_TOKEN_TTL_SEC}",
                self.max_token_ttl_sec
            ));
        }
        Ok(())
    }

    /// Returns the JWKS URL, which an enabled section must set.
    pub(crate) fn required_jwks_url(&self) -> eyre::Result<&Url> {
        self.jwks_url
            .as_ref()
            .ok_or_else(|| eyre::eyre!("[node_auth.dsx] jwks_url must be set when enabled = true"))
    }
}

/// One accepted token subject, with the DPU serial left open.
///
/// Written as the complete SPIFFE ID with `{serial}` in place of the one path
/// segment that carries the DPU serial, for example
/// `spiffe://operator-1.ds9.dsx.nvid.id/dpu/{serial}/dpuservice/carbide-dpu-agent/namespace/dpf-operator-system`.
/// A token's `sub` matches only when everything outside the placeholder is
/// identical and the placeholder's segment is a serial in DPF's normalized
/// form, so the trust domain, service, and namespace are all pinned.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DsxSubjectTemplate {
    /// Everything before the serial, ending in the `/` that opens its segment.
    prefix: String,
    /// Everything after the serial: empty, or beginning with `/`.
    suffix: String,
}

/// Why a string is not a usable [`DsxSubjectTemplate`].
#[derive(Debug, PartialEq, thiserror::Error)]
pub enum DsxSubjectTemplateError {
    /// The template does not contain `{serial}` exactly once.
    #[error("subject must contain {{serial}} exactly once")]
    PlaceholderCount,
    /// The template contains a brace outside `{serial}`, such as a
    /// placeholder this type does not define.
    #[error("subject must not contain braces other than {{serial}}")]
    UnknownPlaceholder,
    /// `{serial}` is not a complete path segment, so a serial could not be
    /// told apart from its neighbors.
    #[error("{{serial}} must be a whole path segment")]
    PartialSegment,
    /// The template is not a SPIFFE ID once a serial is substituted.
    #[error("subject is not a SPIFFE ID: {0}")]
    NotSpiffeId(SpiffeIdError),
}

impl FromStr for DsxSubjectTemplate {
    type Err = DsxSubjectTemplateError;

    fn from_str(template: &str) -> Result<Self, Self::Err> {
        let mut parts = template.split(SERIAL_PLACEHOLDER);
        let (Some(prefix), Some(suffix), None) = (parts.next(), parts.next(), parts.next()) else {
            return Err(DsxSubjectTemplateError::PlaceholderCount);
        };
        if prefix.contains(['{', '}']) || suffix.contains(['{', '}']) {
            return Err(DsxSubjectTemplateError::UnknownPlaceholder);
        }
        // The scheme prefix also ends in `/`: a placeholder directly after it
        // would stand for the trust domain, not a path segment.
        if !prefix.ends_with('/')
            || prefix == "spiffe://"
            || !(suffix.is_empty() || suffix.starts_with('/'))
        {
            return Err(DsxSubjectTemplateError::PartialSegment);
        }
        SpiffeId::new(&format!("{prefix}0{suffix}"))
            .map_err(DsxSubjectTemplateError::NotSpiffeId)?;
        Ok(Self {
            prefix: prefix.to_string(),
            suffix: suffix.to_string(),
        })
    }
}

impl TryFrom<String> for DsxSubjectTemplate {
    type Error = DsxSubjectTemplateError;

    fn try_from(template: String) -> Result<Self, Self::Error> {
        template.parse()
    }
}

impl From<DsxSubjectTemplate> for String {
    fn from(template: DsxSubjectTemplate) -> Self {
        template.to_string()
    }
}

impl fmt::Display for DsxSubjectTemplate {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{SERIAL_PLACEHOLDER}{}", self.prefix, self.suffix)
    }
}

impl DsxSubjectTemplate {
    /// Returns the DPU serial `subject` names, or `None` when `subject` is not
    /// this template with a normalized serial in place of `{serial}`.
    pub(crate) fn serial(&self, subject: &str) -> Option<NormalizedDpuSerial> {
        let segment = subject
            .strip_prefix(self.prefix.as_str())?
            .strip_suffix(self.suffix.as_str())?;
        NormalizedDpuSerial::from_subject_segment(segment)
    }
}

/// A DPU serial in the form DPF builds SPIFFE IDs from: 1 to 64 characters,
/// each a lowercase RFC 3986 unreserved character (`a-z`, `0-9`, `-`, `.`,
/// `_`, `~`).
///
/// Inventory records serials as the hardware reports them, usually in upper
/// case, so the two forms must not be compared directly.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) struct NormalizedDpuSerial(String);

impl NormalizedDpuSerial {
    /// Normalizes a serial from inventory the way DPF does, by trimming and
    /// lowercasing it. Returns `None` for a serial DPF cannot build an
    /// identity from, which therefore never appears in a token subject.
    pub(crate) fn from_inventory(raw: &str) -> Option<Self> {
        // DPF lowercases one character to one character. `str::to_lowercase`
        // does not: it turns U+0130 into `i` plus a combining dot, which
        // would drop a serial here that DPF accepts as ASCII, and with it the
        // evidence that two DPUs share a normalized serial.
        let lowercased: String = raw
            .trim()
            .chars()
            .map(|character| character.to_lowercase().next().unwrap_or(character))
            .collect();
        Self::from_subject_segment(&lowercased)
    }

    /// Accepts a subject path segment only when it is already normalized. A
    /// segment that would need normalizing was not written by DPF.
    fn from_subject_segment(segment: &str) -> Option<Self> {
        let normalized = !segment.is_empty()
            && segment.len() <= MAX_SERIAL_LEN
            && segment.bytes().all(|byte| {
                byte.is_ascii_lowercase()
                    || byte.is_ascii_digit()
                    || matches!(byte, b'-' | b'.' | b'_' | b'~')
            });
        normalized.then(|| Self(segment.to_string()))
    }
}

impl fmt::Display for NormalizedDpuSerial {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};

    use super::*;

    const DSX_SUBJECT: &str = "spiffe://operator-1.ds9.dsx.nvid.id/dpu/{serial}/dpuservice/nico-dpu-agent/namespace/dpf-operator-system";

    fn template(template: &str) -> DsxSubjectTemplate {
        template.parse().expect("test template parses")
    }

    #[test]
    fn subject_template_parsing() {
        scenarios!(
            run = |input: &str| input
                .parse::<DsxSubjectTemplate>()
                .map(|template| template.to_string());

            "accepted layouts round-trip" {
                DSX_SUBJECT => Yields(DSX_SUBJECT.to_string()),
                "spiffe://cs.internal/dpu/{serial}" => Yields("spiffe://cs.internal/dpu/{serial}".to_string()),
                "spiffe://cs.internal/{serial}/service/ns/agent" => Yields("spiffe://cs.internal/{serial}/service/ns/agent".to_string()),
            }

            "the serial placeholder must appear exactly once" {
                "spiffe://cs.internal/dpu/agent" => FailsWith(DsxSubjectTemplateError::PlaceholderCount),
                "spiffe://cs.internal/{serial}/{serial}" => FailsWith(DsxSubjectTemplateError::PlaceholderCount),
            }

            "no other placeholder is defined" {
                "spiffe://cs.internal/dpu/{serial}/namespace/{namespace}" => FailsWith(DsxSubjectTemplateError::UnknownPlaceholder),
            }

            "the serial must be one whole path segment" {
                "spiffe://cs.internal/dpu-{serial}/agent" => FailsWith(DsxSubjectTemplateError::PartialSegment),
                "spiffe://cs.internal/dpu/{serial}-agent" => FailsWith(DsxSubjectTemplateError::PartialSegment),
                "spiffe://{serial}/dpu/agent" => FailsWith(DsxSubjectTemplateError::PartialSegment),
                "spiffe://{serial}" => FailsWith(DsxSubjectTemplateError::PartialSegment),
            }

            "the result must be a SPIFFE ID" {
                "https://cs.internal/dpu/{serial}" => FailsWith(DsxSubjectTemplateError::NotSpiffeId(SpiffeIdError::WrongScheme)),
                "spiffe://cs.internal/dpu/{serial}/" => FailsWith(DsxSubjectTemplateError::NotSpiffeId(SpiffeIdError::TrailingSlash)),
                "spiffe://cs.internal//{serial}" => FailsWith(DsxSubjectTemplateError::NotSpiffeId(SpiffeIdError::EmptySegment)),
            }
        );
    }

    #[test]
    fn subject_matching_pins_everything_but_the_serial() {
        let template = template(DSX_SUBJECT);
        let subject = |serial: &str, service: &str, namespace: &str| {
            format!(
                "spiffe://operator-1.ds9.dsx.nvid.id/dpu/{serial}/dpuservice/{service}/namespace/{namespace}"
            )
        };

        value_scenarios!(
            run = |subject: String| template.serial(&subject).map(|serial| serial.to_string());

            "the configured service on any DPU" {
                subject("mt2440600yyw", "nico-dpu-agent", "dpf-operator-system") => Some("mt2440600yyw".to_string()),
                subject("a-b.c_d~e", "nico-dpu-agent", "dpf-operator-system") => Some("a-b.c_d~e".to_string()),
            }

            "another service, namespace, or trust domain" {
                subject("mt2440600yyw", "tenant-service", "dpf-operator-system") => None,
                subject("mt2440600yyw", "nico-dpu-agent", "tenant-ns") => None,
                "spiffe://operator-2.ds9.dsx.nvid.id/dpu/mt2440600yyw/dpuservice/nico-dpu-agent/namespace/dpf-operator-system".to_string() => None,
                format!("{}/role/admin", subject("mt2440600yyw", "nico-dpu-agent", "dpf-operator-system")) => None,
            }

            "a serial segment DPF would not have written" {
                subject("MT2440600YYW", "nico-dpu-agent", "dpf-operator-system") => None,
                subject("", "nico-dpu-agent", "dpf-operator-system") => None,
                subject("a/b", "nico-dpu-agent", "dpf-operator-system") => None,
                subject(&"a".repeat(65), "nico-dpu-agent", "dpf-operator-system") => None,
            }
        );
    }

    #[test]
    fn inventory_serials_normalize_as_dpf_does() {
        value_scenarios!(
            run = |raw: &str| NormalizedDpuSerial::from_inventory(raw).map(|serial| serial.to_string());

            "trimmed and lowercased" {
                " MT2440600YYW\n" => Some("mt2440600yyw".to_string()),
                "mt2440600yyw" => Some("mt2440600yyw".to_string()),
            }

            "length is bounded after trimming" {
                "A".repeat(64).as_str() => Some("a".repeat(64)),
                "A".repeat(65).as_str() => None,
            }

            "lowercased one character at a time, as DPF does" {
                "MT\u{130}1" => Some("mti1".to_string()),
                "MT\u{212a}1" => Some("mtk1".to_string()),
            }

            "rejected rather than repaired" {
                "" => None,
                "   " => None,
                "MT 2440" => None,
                "MT/2440" => None,
                "MT2440é" => None,
            }
        );
    }

    fn enabled() -> DsxNodeAuthConfig {
        DsxNodeAuthConfig {
            enabled: true,
            issuer: "https://identity-keys.example.test".to_string(),
            jwks_url: Some(
                Url::parse("https://identity-keys.example.test/.well-known/jwks.json")
                    .expect("test URL parses"),
            ),
            subjects: vec![template(DSX_SUBJECT)],
            ..DsxNodeAuthConfig::default()
        }
    }

    #[test]
    fn enabled_section_must_be_complete() {
        let with_jwks_url = |url: &str| DsxNodeAuthConfig {
            jwks_url: Some(Url::parse(url).expect("test URL parses")),
            ..enabled()
        };

        scenarios!(
            run = |config: DsxNodeAuthConfig| config.validate().map_err(drop);

            "usable" {
                enabled() => Yields(()),
                DsxNodeAuthConfig { max_token_ttl_sec: DPF_TOKEN_TTL_SEC, ..enabled() } => Yields(()),
                DsxNodeAuthConfig { max_token_ttl_sec: NODE_AUTH_MAX_TOKEN_TTL_SEC, ..enabled() } => Yields(()),
            }

            "a disabled section may be incomplete" {
                DsxNodeAuthConfig::default() => Yields(()),
                DsxNodeAuthConfig { enabled: false, max_token_ttl_sec: 0, ..enabled() } => Yields(()),
            }

            "a jwks_url is checked even while disabled" {
                DsxNodeAuthConfig { enabled: false, ..with_jwks_url("https://user:secret@identity-keys.example.test/jwks.json") } => Fails,
            }

            "issuer" {
                DsxNodeAuthConfig { issuer: String::new(), ..enabled() } => Fails,
                DsxNodeAuthConfig { issuer: " https://identity-keys.example.test".to_string(), ..enabled() } => Fails,
            }

            "jwks_url" {
                DsxNodeAuthConfig { jwks_url: None, ..enabled() } => Fails,
                with_jwks_url("http://identity-keys.example.test/jwks.json") => Fails,
                with_jwks_url("https://user:secret@identity-keys.example.test/jwks.json") => Fails,
            }

            "subjects" {
                DsxNodeAuthConfig { subjects: Vec::new(), ..enabled() } => Fails,
                DsxNodeAuthConfig { subjects: vec![template(DSX_SUBJECT), template(DSX_SUBJECT)], ..enabled() } => Fails,
            }

            "max_token_ttl_sec" {
                DsxNodeAuthConfig { max_token_ttl_sec: DPF_TOKEN_TTL_SEC - 1, ..enabled() } => Fails,
                DsxNodeAuthConfig { max_token_ttl_sec: NODE_AUTH_MAX_TOKEN_TTL_SEC + 1, ..enabled() } => Fails,
            }
        );
    }
}
