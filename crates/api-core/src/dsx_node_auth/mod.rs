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

//! DSX node-auth: validation of the workload tokens a DPU deployed through
//! DPF presents in place of a NICo-issued machine certificate.
//!
//! The token is a JWT-SVID signed by the site's workload-identity issuer, not
//! by the node, so nothing in it can be checked against NICo's own PKI.
//! [`DsxJwtValidator`] verifies, in order:
//!
//! 1. the signature, with the key the issuer publishes under the token's
//!    `kid`, using an asymmetric algorithm that key permits;
//! 2. the registered claims: `iss` exactly, `aud` containing `nico-api`,
//!    `exp` and `nbf`, and a bounded lifetime;
//! 3. the subject, which must be one of the configured subjects with a DPU
//!    serial in place of `{serial}`, pinning the trust domain, service, and
//!    namespace;
//! 4. that the serial belongs to exactly one DPU in inventory.
//!
//! Every key the issuer publishes is trusted to sign for any DPU: the claims
//! are written by whoever holds the key. The checks above keep an honest
//! issuer's tokens for other sites and other services out; they do not
//! contain a compromised signing key.
//!
//! The issuer vouches for the serial; inventory decides which machine that
//! is. The result is the SPIFFE URI a machine certificate for that DPU would
//! carry, which the authn middleware maps through the same `SpiffeContext` as
//! certificates and node-auth tokens, so the principal and RBAC are unchanged.
//!
//! Validation is synchronous and touches neither the network nor the
//! database: the signing keys and the DPU serials are mirrored in memory and
//! refreshed by two background tasks.

mod jwks;
mod serial_directory;

use std::sync::Arc;

use carbide_authn::config::TrustConfig;
use carbide_authn::middleware::BearerTokenAuthenticator;
use carbide_authn::spiffe_id::{SpiffeIdError, TrustDomain};
use carbide_instrument::{Instrumentation, LabelValue};
use carbide_uuid::machine::DpuMachineId;
use eyre::WrapErr;
use jsonwebtoken::{Algorithm, Validation, decode, decode_header};
use serde::Deserialize;
use sqlx::PgPool;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use self::jwks::{ACCEPTED_ALGORITHMS, JwksCache, KeyError};
use self::serial_directory::DpuSerialDirectory;
use crate::cfg::dsx_node_auth::{DsxNodeAuthConfig, DsxSubjectTemplate, NormalizedDpuSerial};

/// Why a presented token was rejected. Rejection means the request proceeds
/// without a bearer principal.
#[derive(Debug, thiserror::Error)]
enum Rejection {
    #[error("malformed JWT: {0}")]
    Malformed(jsonwebtoken::errors::Error),
    #[error("signature algorithm {0:?} is not accepted")]
    Algorithm(Algorithm),
    #[error("the JWT header has a crit parameter, and no critical extension is supported")]
    CriticalExtension,
    #[error("the JWT header names no signing key")]
    NoKeyId,
    #[error("the signing key the JWT names is not published by the issuer")]
    UnknownKey { kid: String },
    #[error("no signing key the JWT names permits {algorithm:?}")]
    KeyAlgorithm { kid: String, algorithm: Algorithm },
    #[error("signature or claims validation failed: {0}")]
    Claims(jsonwebtoken::errors::Error),
    #[error("token lifetime exceeds the allowed maximum")]
    Lifetime,
    #[error("system clock is before the UNIX epoch")]
    Clock,
    #[error("the subject is not an accepted DPU subject")]
    Subject { subject: String },
    #[error("the configured subjects read different DPU serials from the subject")]
    ConflictingSubjects { subject: String },
    #[error("no single DPU is registered under serial {0}")]
    UnknownSerial(NormalizedDpuSerial),
}

/// The stage of validation that rejected a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, carbide_instrument::LabelValue)]
enum RejectReason {
    Malformed,
    Algorithm,
    UnknownKey,
    Claims,
    Lifetime,
    Subject,
    UnknownSerial,
}

impl Rejection {
    fn reason(&self) -> RejectReason {
        match self {
            Self::Malformed(_) | Self::CriticalExtension | Self::NoKeyId => RejectReason::Malformed,
            Self::Algorithm(_) | Self::KeyAlgorithm { .. } => RejectReason::Algorithm,
            Self::UnknownKey { .. } => RejectReason::UnknownKey,
            Self::Claims(_) => RejectReason::Claims,
            Self::Lifetime | Self::Clock => RejectReason::Lifetime,
            Self::Subject { .. } | Self::ConflictingSubjects { .. } => RejectReason::Subject,
            Self::UnknownSerial(_) => RejectReason::UnknownSerial,
        }
    }

    /// The key ID the token named, when that key is why it was rejected. The
    /// sender chose it, and nothing has vouched for it.
    fn key_id(&self) -> Option<&str> {
        match self {
            Self::UnknownKey { kid } | Self::KeyAlgorithm { kid, .. } => Some(kid),
            _ => None,
        }
    }

    /// The token's subject, when the subject is why it was rejected. The
    /// signature had verified by then, so the issuer wrote it.
    fn subject(&self) -> Option<&str> {
        match self {
            Self::Subject { subject } | Self::ConflictingSubjects { subject } => Some(subject),
            _ => None,
        }
    }
}

/// How the validation of one presented token ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ValidationResult {
    Accepted,
    Rejected(RejectReason),
}

/// Written by hand because the derive covers fieldless enums only. The values
/// stay bounded: `accepted`, or the label of one [`RejectReason`].
impl LabelValue for ValidationResult {
    fn label_value(&self) -> opentelemetry::StringValue {
        match self {
            Self::Accepted => "accepted".into(),
            Self::Rejected(reason) => reason.label_value(),
        }
    }
}

/// A bearer token the DSX validator checked, counted by how the check ended:
/// accepted, or the stage that refused it. The outcome is logged separately,
/// under the `node_auth` target that every other node-auth message uses.
#[derive(carbide_instrument::Event)]
#[event(
    event_name = "dsx_node_token_validated",
    metric_name = "carbide_node_auth_dsx_token_validations_total",
    component = "nico-api",
    log = off,
    metric = counter,
    describe = "Number of bearer tokens the DSX workload-token validator checked, by result"
)]
struct DsxTokenValidated {
    #[label]
    result: ValidationResult,
}

/// The claims read from a token.
#[derive(Debug, Deserialize)]
struct Claims {
    /// Never read: `jsonwebtoken` has already compared it with the configured
    /// issuer. Declared as a string so that a token listing several issuers
    /// is refused, where `jsonwebtoken` alone accepts a list that contains
    /// the expected one.
    #[serde(rename = "iss")]
    _iss: String,
    sub: String,
    /// Required here so the bounded-lifetime check cannot be dodged by
    /// omitting it.
    iat: u64,
    exp: u64,
}

/// Validates DSX workload tokens and resolves them to the calling DPU.
pub(crate) struct DsxJwtValidator {
    instrumentation: Instrumentation,
    /// The checks that do not depend on a token's signing algorithm, which is
    /// set per token from its header.
    validation: Validation,
    subjects: Vec<DsxSubjectTemplate>,
    max_token_ttl_sec: u64,
    jwks: Arc<JwksCache>,
    directory: Arc<DpuSerialDirectory>,
    /// Where machine identities live, as the authn middleware reads them: it
    /// takes the trust domain as a bare name or as a SPIFFE ID.
    trust_domain: TrustDomain,
    machine_base_path: String,
}

impl DsxJwtValidator {
    /// Builds the validator for an enabled `[node_auth.dsx]` section and
    /// starts the tasks that keep its signing keys and DPU serials current.
    /// Both stop when `cancel_token` is cancelled.
    ///
    /// Fails only on what the configuration itself gets wrong. An unreachable
    /// issuer does not fail startup: tokens are rejected until its keys have
    /// been read once.
    pub(crate) fn start(
        config: &DsxNodeAuthConfig,
        trust: &TrustConfig,
        db_pool: PgPool,
        instrumentation: Instrumentation,
        join_set: &mut JoinSet<()>,
        cancel_token: CancellationToken,
    ) -> eyre::Result<Arc<Self>> {
        let jwks = Arc::new(JwksCache::new(
            config.required_jwks_url()?.clone(),
            config.jwks_root_ca.clone(),
        )?);
        let directory = Arc::new(DpuSerialDirectory::new());
        let validator = Self::new(
            config,
            trust,
            instrumentation.clone(),
            jwks.clone(),
            directory.clone(),
        )
        .wrap_err("[auth.trust] spiffe_trust_domain is not a SPIFFE trust domain")?;

        join_set
            .build_task()
            .name("dsx signing key refresh")
            .spawn(jwks.run(instrumentation, cancel_token.clone()))
            .wrap_err("could not start the DSX signing key refresh task")?;
        join_set
            .build_task()
            .name("dsx dpu serial refresh")
            .spawn(directory.run(db_pool, cancel_token))
            .wrap_err("could not start the DSX DPU serial refresh task")?;

        Ok(Arc::new(validator))
    }

    fn new(
        config: &DsxNodeAuthConfig,
        trust: &TrustConfig,
        instrumentation: Instrumentation,
        jwks: Arc<JwksCache>,
        directory: Arc<DpuSerialDirectory>,
    ) -> Result<Self, SpiffeIdError> {
        // The algorithm is replaced per token; see `validate`.
        let mut validation = Validation::new(Algorithm::ES256);
        validation.set_audience(&[::rpc::node_jwt::NODE_JWT_AUDIENCE]);
        validation.set_issuer(&[&config.issuer]);
        validation.set_required_spec_claims(&["exp", "sub", "aud", "iss"]);
        validation.validate_nbf = true;

        Ok(Self {
            instrumentation,
            validation,
            subjects: config.subjects.clone(),
            max_token_ttl_sec: u64::from(config.max_token_ttl_sec),
            jwks,
            directory,
            trust_domain: TrustDomain::new(&trust.spiffe_trust_domain)?,
            machine_base_path: trust.spiffe_machine_base_path.clone(),
        })
    }

    fn validate(&self, token: &str) -> Result<DpuMachineId, Rejection> {
        // 1. The token must be signed by a key the issuer publishes, with an
        //    asymmetric algorithm that key permits.
        let header = decode_header(token).map_err(Rejection::Malformed)?;
        // `crit` lists header extensions the recipient must support, and
        // RFC 7515 section 4.1.11 has it refuse a token that lists one it
        // does not. None is supported here, and `jsonwebtoken` reads the
        // parameter without acting on it.
        if header.crit.is_some() {
            return Err(Rejection::CriticalExtension);
        }
        if !ACCEPTED_ALGORITHMS.contains(&header.alg) {
            return Err(Rejection::Algorithm(header.alg));
        }
        let kid = header.kid.as_deref().ok_or(Rejection::NoKeyId)?;
        let key = self
            .jwks
            .key(kid, header.alg)
            .map_err(|error| match error {
                KeyError::Unknown => Rejection::UnknownKey {
                    kid: kid.to_string(),
                },
                KeyError::AlgorithmNotPermitted => Rejection::KeyAlgorithm {
                    kid: kid.to_string(),
                    algorithm: header.alg,
                },
            })?;
        // `jsonwebtoken` requires every listed algorithm to belong to the
        // key's family, so the list is this token's algorithm alone.
        let mut validation = self.validation.clone();
        validation.algorithms = vec![header.alg];
        let claims = decode::<Claims>(token, &key.decoding_key, &validation)
            .map_err(Rejection::Claims)?
            .claims;

        // 2. Bounded lifetime. The issuer chooses `iat` and `exp`; a token
        //    that outlives the configured maximum is refused even so.
        //    `jsonwebtoken` already rejected an expired token above.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_err(|_| Rejection::Clock)?
            .as_secs();
        if !crate::node_auth::lifetime_is_bounded(
            claims.iat,
            claims.exp,
            now,
            self.max_token_ttl_sec,
            validation.leeway,
        ) {
            return Err(Rejection::Lifetime);
        }

        // 3. The subject must be a configured subject on some DPU. Two
        //    configured subjects can match one token; if they then disagree
        //    about the serial, neither is believed.
        let mut serials = self
            .subjects
            .iter()
            .filter_map(|subject| subject.serial(&claims.sub));
        let first = serials.next();
        let conflicting = first
            .as_ref()
            .is_some_and(|serial| serials.any(|other| other != *serial));
        let Some(serial) = first else {
            return Err(Rejection::Subject {
                subject: claims.sub,
            });
        };
        if conflicting {
            return Err(Rejection::ConflictingSubjects {
                subject: claims.sub,
            });
        }

        // 4. That DPU must be the only one inventory holds under the serial.
        self.directory
            .machine(&serial)
            .ok_or(Rejection::UnknownSerial(serial))
    }
}

impl BearerTokenAuthenticator for DsxJwtValidator {
    fn spiffe_id_from_bearer(&self, token: &str) -> Option<String> {
        match self.validate(token) {
            Ok(machine_id) => {
                self.instrumentation.emit(DsxTokenValidated {
                    result: ValidationResult::Accepted,
                });
                tracing::debug!(
                    target: "node_auth",
                    %machine_id,
                    "node-auth: accepted DSX bearer token"
                );
                Some(carbide_secrets::certificates::machine_spiffe_uri(
                    self.trust_domain.as_ref(),
                    &self.machine_base_path,
                    &machine_id.to_string(),
                ))
            }
            Err(rejection) => {
                let reason = rejection.reason();
                self.instrumentation.emit(DsxTokenValidated {
                    result: ValidationResult::Rejected(reason),
                });
                tracing::debug!(
                    target: "node_auth",
                    reason = reason.label_value().as_str(),
                    kid = rejection.key_id(),
                    subject = rejection.subject(),
                    error = %rejection,
                    "node-auth: rejected DSX bearer token"
                );
                None
            }
        }
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use jsonwebtoken::Header;

    use super::jwks::test_support::IssuerKey;
    use super::*;

    pub(crate) const ISSUER: &str = "https://identity-keys.example.test";
    pub(crate) const SUBJECT_TEMPLATE: &str = "spiffe://operator-1.ds9.dsx.nvid.id/dpu/{serial}/dpuservice/nico-dpu-agent/namespace/dpf-operator-system";
    /// The serial of the fixture's DPU as discovery records it.
    pub(crate) const RECORDED_SERIAL: &str = "MT2440600YYW";

    pub(crate) fn dpu() -> DpuMachineId {
        MachineId::new(
            MachineIdSource::ProductBoardChassisSerial,
            [7; 32],
            MachineType::Dpu,
        )
        .try_into()
        .expect("a DPU machine ID")
    }

    pub(crate) fn trust() -> TrustConfig {
        TrustConfig {
            spiffe_trust_domain: "forge.local".to_string(),
            spiffe_service_base_paths: vec!["/forge-system/sa/".to_string()],
            spiffe_machine_base_path: "/forge-system/machine/".to_string(),
            additional_issuer_cns: Vec::new(),
        }
    }

    pub(crate) fn subject(template: &str) -> DsxSubjectTemplate {
        DsxSubjectTemplate::try_from(template.to_string()).expect("test subject parses")
    }

    /// An enabled section that trusts [`ISSUER`] for [`SUBJECT_TEMPLATE`].
    pub(crate) fn config() -> DsxNodeAuthConfig {
        DsxNodeAuthConfig {
            enabled: true,
            issuer: ISSUER.to_string(),
            subjects: vec![subject(SUBJECT_TEMPLATE)],
            ..DsxNodeAuthConfig::default()
        }
    }

    /// An issuer whose one signing key the validator trusts, and one DPU in
    /// inventory under [`RECORDED_SERIAL`].
    pub(crate) struct Fixture {
        pub(super) key: IssuerKey,
        pub(crate) validator: Arc<DsxJwtValidator>,
    }

    impl Fixture {
        /// A fixture whose DPU is [`dpu`], with identities under [`trust`].
        pub(crate) fn new(instrumentation: Instrumentation) -> Self {
            Self::for_dpu(dpu(), &trust(), instrumentation)
        }

        /// A fixture whose DPU is `machine_id`, with identities under `trust`.
        pub(crate) fn for_dpu(
            machine_id: DpuMachineId,
            trust: &TrustConfig,
            instrumentation: Instrumentation,
        ) -> Self {
            Self::build(
                IssuerKey::generate("key-1"),
                &config(),
                machine_id,
                trust,
                instrumentation,
            )
        }

        pub(super) fn build(
            key: IssuerKey,
            config: &DsxNodeAuthConfig,
            machine_id: DpuMachineId,
            trust: &TrustConfig,
            instrumentation: Instrumentation,
        ) -> Self {
            let validator = DsxJwtValidator::new(
                config,
                trust,
                instrumentation,
                Arc::new(JwksCache::holding(&[&key])),
                Arc::new(DpuSerialDirectory::holding(&[(
                    machine_id,
                    RECORDED_SERIAL,
                )])),
            )
            .expect("the test trust domain parses");
            let validator = Arc::new(validator);
            Self { key, validator }
        }

        /// The claims of a token the validator accepts for the fixture's DPU,
        /// issued now for two minutes.
        pub(crate) fn claims(&self) -> serde_json::Value {
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("system clock is after the UNIX epoch")
                .as_secs();
            serde_json::json!({
                "iss": ISSUER,
                "aud": ["nico-api"],
                "sub": SUBJECT_TEMPLATE.replace("{serial}", &RECORDED_SERIAL.to_lowercase()),
                "iat": now,
                "nbf": now,
                "exp": now + 120,
            })
        }

        /// Signs `claims` as the issuer would.
        pub(crate) fn token(&self, claims: &serde_json::Value) -> String {
            self.token_with(self.header(self.key.algorithm), claims, &self.key)
        }

        pub(super) fn header(&self, algorithm: Algorithm) -> Header {
            let mut header = Header::new(algorithm);
            header.kid = Some(self.key.kid.clone());
            header
        }

        pub(super) fn token_with(
            &self,
            header: Header,
            claims: &serde_json::Value,
            key: &IssuerKey,
        ) -> String {
            jsonwebtoken::encode(&header, claims, &key.encoding_key).expect("test token encodes")
        }
    }
}

#[cfg(test)]
mod tests {
    use base64::Engine as _;
    use carbide_instrument::testing::{MetricsCapture, capture_logs};
    use carbide_test_support::{Check, check_values};
    use jsonwebtoken::Header;

    use super::jwks::test_support::IssuerKey;
    use super::test_support::*;
    use super::*;

    fn fixture() -> Fixture {
        Fixture::new(Instrumentation::noop())
    }

    fn fixture_with(key: IssuerKey, config: &DsxNodeAuthConfig) -> Fixture {
        Fixture::build(key, config, dpu(), &trust(), Instrumentation::noop())
    }

    /// `claims` with `field` replaced, or removed when `value` is null.
    fn with(
        mut claims: serde_json::Value,
        field: &str,
        value: serde_json::Value,
    ) -> serde_json::Value {
        let object = claims.as_object_mut().expect("claims are an object");
        if value.is_null() {
            object.remove(field);
        } else {
            object.insert(field.to_string(), value);
        }
        claims
    }

    fn issued_at(claims: &serde_json::Value) -> u64 {
        claims["iat"].as_u64().expect("claims carry an issue time")
    }

    fn reason(fixture: &Fixture, token: &str) -> Option<RejectReason> {
        fixture
            .validator
            .validate(token)
            .err()
            .map(|rejection| rejection.reason())
    }

    /// One row per kind of signing key the verifier is given, each resolving
    /// to what a machine certificate for the DPU carries.
    #[test]
    fn a_token_signed_by_a_published_key_resolves_to_the_dpu_machine_identity() {
        check_values(
            [Algorithm::ES256, Algorithm::ES384, Algorithm::EdDSA].map(|algorithm| Check {
                scenario: "a key of the issuer",
                input: algorithm,
                expect: Some(format!(
                    "spiffe://forge.local/forge-system/machine/{}",
                    dpu()
                )),
            }),
            |algorithm| {
                let fixture = fixture_with(IssuerKey::generate_for("key-1", algorithm), &config());
                fixture
                    .validator
                    .spiffe_id_from_bearer(&fixture.token(&fixture.claims()))
            },
        );
    }

    /// `[auth.trust]` may write the trust domain as a SPIFFE ID, which the
    /// authn middleware reads as the same domain. The identity must not
    /// depend on the spelling, or the middleware would not recognize it.
    #[test]
    fn a_trust_domain_written_as_a_spiffe_id_names_the_same_machine() {
        let fixture = Fixture::for_dpu(
            dpu(),
            &TrustConfig {
                spiffe_trust_domain: "spiffe://forge.local".to_string(),
                ..trust()
            },
            Instrumentation::noop(),
        );

        assert_eq!(
            fixture
                .validator
                .spiffe_id_from_bearer(&fixture.token(&fixture.claims())),
            Some(format!(
                "spiffe://forge.local/forge-system/machine/{}",
                dpu()
            ))
        );
    }

    /// Each claim the validator relies on is checked on its own: one wrong
    /// value rejects an otherwise valid, correctly signed token.
    #[test]
    fn one_wrong_claim_rejects_a_correctly_signed_token() {
        let fixture = fixture();
        // Every row varies this one set of claims, so no row depends on the
        // clock moving between two reads.
        let valid = fixture.claims();
        let issued_at = issued_at(&valid);
        let claims = |field: &str, value: serde_json::Value| with(valid.clone(), field, value);

        check_values(
            [
                Check {
                    scenario: "unchanged",
                    input: valid.clone(),
                    expect: None,
                },
                Check {
                    scenario: "another issuer",
                    input: claims("iss", "https://elsewhere.example.test".into()),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "a list of issuers that contains the configured one",
                    input: claims(
                        "iss",
                        serde_json::json!(["https://elsewhere.example.test", ISSUER]),
                    ),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "no issuer",
                    input: claims("iss", serde_json::Value::Null),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "another audience",
                    input: claims("aud", serde_json::json!(["openbao"])),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "one of several audiences",
                    input: claims("aud", serde_json::json!(["openbao", "nico-api"])),
                    expect: None,
                },
                Check {
                    scenario: "expired",
                    input: with(
                        claims("iat", (issued_at - 600).into()),
                        "exp",
                        (issued_at - 300).into(),
                    ),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "not valid yet",
                    input: claims("nbf", (issued_at + 300).into()),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "no issue time",
                    input: claims("iat", serde_json::Value::Null),
                    expect: Some(RejectReason::Claims),
                },
                Check {
                    scenario: "lifetime one second over the maximum",
                    input: claims("exp", (issued_at + 901).into()),
                    expect: Some(RejectReason::Lifetime),
                },
                Check {
                    scenario: "another service on the same DPU",
                    input: claims(
                        "sub",
                        "spiffe://operator-1.ds9.dsx.nvid.id/dpu/mt2440600yyw/dpuservice/tenant-service/namespace/dpf-operator-system".into(),
                    ),
                    expect: Some(RejectReason::Subject),
                },
                Check {
                    scenario: "a DPU inventory does not hold",
                    input: claims(
                        "sub",
                        SUBJECT_TEMPLATE.replace("{serial}", "mt0000000000").into(),
                    ),
                    expect: Some(RejectReason::UnknownSerial),
                },
            ],
            |claims| reason(&fixture, &fixture.token(&claims)),
        );
    }

    /// The header is the sender's to write, so nothing in it may pick a
    /// weaker check than the published key calls for.
    #[test]
    fn the_header_cannot_choose_the_key_or_algorithm() {
        let fixture = fixture();
        let claims = fixture.claims();
        let unpublished = IssuerKey::generate(&fixture.key.kid);
        let without_kid = Header::new(Algorithm::ES256);
        let mut unknown_kid = fixture.header(Algorithm::ES256);
        unknown_kid.kid = Some("key-2".to_string());
        let mut critical_extension = fixture.header(Algorithm::ES256);
        critical_extension.crit = Some(vec!["exp".to_string()]);
        // A P-256 key cannot produce an ES384 signature, so only the header is
        // rewritten: the check under test runs before the signature is read.
        let other_algorithm = {
            let token = fixture.token(&claims);
            let (_, payload_and_signature) = token.split_once('.').expect("a JWT has a header");
            let header = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(
                serde_json::to_vec(&fixture.header(Algorithm::ES384)).expect("header serializes"),
            );
            format!("{header}.{payload_and_signature}")
        };
        let symmetric = jsonwebtoken::encode(
            &fixture.header(Algorithm::HS256),
            &claims,
            &jsonwebtoken::EncodingKey::from_secret(b"public key bytes"),
        )
        .expect("test token encodes");

        check_values(
            [
                Check {
                    scenario: "not a JWT",
                    input: "not.a.jwt".to_string(),
                    expect: Some(RejectReason::Malformed),
                },
                Check {
                    scenario: "no key ID",
                    input: fixture.token_with(without_kid, &claims, &fixture.key),
                    expect: Some(RejectReason::Malformed),
                },
                // Signed by the published key and valid in every other way.
                Check {
                    scenario: "a critical header extension",
                    input: fixture.token_with(critical_extension, &claims, &fixture.key),
                    expect: Some(RejectReason::Malformed),
                },
                Check {
                    scenario: "a key ID the issuer does not publish",
                    input: fixture.token_with(unknown_kid, &claims, &fixture.key),
                    expect: Some(RejectReason::UnknownKey),
                },
                Check {
                    scenario: "a symmetric algorithm",
                    input: symmetric,
                    expect: Some(RejectReason::Algorithm),
                },
                Check {
                    scenario: "an algorithm the published key does not permit",
                    input: other_algorithm,
                    expect: Some(RejectReason::Algorithm),
                },
                Check {
                    scenario: "a published key ID over another key's signature",
                    input: fixture.token_with(
                        fixture.header(Algorithm::ES256),
                        &claims,
                        &unpublished,
                    ),
                    expect: Some(RejectReason::Claims),
                },
            ],
            |token| reason(&fixture, &token),
        );
    }

    #[test]
    fn the_configured_lifetime_bound_and_every_subject_reach_the_validator() {
        const SECOND_SUBJECT: &str = "spiffe://operator-1.ds9.dsx.nvid.id/dpu/{serial}/dpuservice/nico-fmds/namespace/dpf-operator-system";
        let key = || IssuerKey::generate("key-1");

        let bounded = fixture_with(
            key(),
            &DsxNodeAuthConfig {
                max_token_ttl_sec: 120,
                ..config()
            },
        );
        let claims = bounded.claims();
        let exp = claims["exp"].as_u64().expect("exp is a number of seconds");
        assert_eq!(
            reason(
                &bounded,
                &bounded.token(&with(claims, "exp", (exp + 1).into()))
            ),
            Some(RejectReason::Lifetime),
            "a token that lives 121 seconds exceeds a 120-second maximum"
        );

        let two_services = fixture_with(
            key(),
            &DsxNodeAuthConfig {
                subjects: vec![subject(SUBJECT_TEMPLATE), subject(SECOND_SUBJECT)],
                ..config()
            },
        );
        let second = with(
            two_services.claims(),
            "sub",
            SECOND_SUBJECT.replace("{serial}", "mt2440600yyw").into(),
        );
        assert_eq!(reason(&two_services, &two_services.token(&second)), None);
    }

    /// Two subjects that read different serials out of one token would make
    /// the DPU depend on their order in the file, so the token is refused.
    #[test]
    fn subjects_that_disagree_about_the_serial_authenticate_nobody() {
        let fixture = fixture_with(
            IssuerKey::generate("key-1"),
            &DsxNodeAuthConfig {
                subjects: vec![
                    subject("spiffe://cs.internal/dpu/{serial}/peer/mt0000000001"),
                    subject("spiffe://cs.internal/dpu/mt2440600yyw/peer/{serial}"),
                ],
                ..config()
            },
        );
        let claims = with(
            fixture.claims(),
            "sub",
            "spiffe://cs.internal/dpu/mt2440600yyw/peer/mt0000000001".into(),
        );

        assert!(matches!(
            fixture.validator.validate(&fixture.token(&claims)),
            Err(Rejection::ConflictingSubjects { .. })
        ));
    }

    /// Every token moves the counter under how its check ended. A rejection
    /// also explains itself at DEBUG under the `node_auth` target, the one
    /// operators are told to enable, and names what the operator has to
    /// compare against the issuer: the key ID or the subject.
    #[test]
    fn each_token_is_counted_by_result_and_a_rejection_is_logged_with_its_cause() {
        const OTHER_SERVICE: &str = "spiffe://operator-1.ds9.dsx.nvid.id/dpu/mt2440600yyw/dpuservice/tenant-service/namespace/dpf-operator-system";
        let metrics = MetricsCapture::owned();
        let fixture = Fixture::new(metrics.instrumentation().clone());
        let claims = fixture.claims();
        let mut unknown_kid = fixture.header(Algorithm::ES256);
        unknown_kid.kid = Some("key-2".to_string());
        let counted = |result: &str| {
            metrics.counter_delta(
                "carbide_node_auth_dsx_token_validations_total",
                &[("result", result)],
            )
        };

        assert!(
            fixture
                .validator
                .spiffe_id_from_bearer(&fixture.token(&claims))
                .is_some()
        );
        assert_eq!(counted("accepted"), 1.0);

        struct Case {
            scenario: &'static str,
            token: String,
            result: &'static str,
            error: &'static str,
            kid: Option<&'static str>,
            subject: Option<&'static str>,
        }
        let cases = [
            Case {
                scenario: "lifetime over the maximum",
                token: fixture.token(&with(
                    claims.clone(),
                    "exp",
                    (issued_at(&claims) + 901).into(),
                )),
                result: "lifetime",
                error: "token lifetime exceeds the allowed maximum",
                kid: None,
                subject: None,
            },
            Case {
                scenario: "a key ID the issuer does not publish",
                token: fixture.token_with(unknown_kid, &claims, &fixture.key),
                result: "unknown_key",
                error: "the signing key the JWT names is not published by the issuer",
                kid: Some("key-2"),
                subject: None,
            },
            Case {
                scenario: "another service on the same DPU",
                token: fixture.token(&with(claims.clone(), "sub", OTHER_SERVICE.into())),
                result: "subject",
                error: "the subject is not an accepted DPU subject",
                kid: None,
                subject: Some(OTHER_SERVICE),
            },
        ];

        for case in cases {
            let logs = capture_logs(|| {
                assert_eq!(
                    fixture.validator.spiffe_id_from_bearer(&case.token),
                    None,
                    "{}",
                    case.scenario
                );
            });

            let rejection = logs
                .iter()
                .find(|log| log.message == "node-auth: rejected DSX bearer token")
                .unwrap_or_else(|| panic!("{}: no rejection log line", case.scenario));
            assert_eq!(rejection.level, tracing::Level::DEBUG, "{}", case.scenario);
            assert_eq!(rejection.target, "node_auth", "{}", case.scenario);
            assert_eq!(
                rejection.field("reason"),
                Some(case.result),
                "{}",
                case.scenario
            );
            assert_eq!(
                rejection.field("error"),
                Some(case.error),
                "{}",
                case.scenario
            );
            assert_eq!(rejection.field("kid"), case.kid, "{}", case.scenario);
            assert_eq!(
                rejection.field("subject"),
                case.subject,
                "{}",
                case.scenario
            );
            assert_eq!(counted(case.result), 1.0, "{}", case.scenario);
        }
    }
}
