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

//! The token issuer's signing keys, mirrored from its JWKS document so that
//! validating a token never waits on the network.

use std::collections::HashMap;
use std::ops::RangeInclusive;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};

use arc_swap::ArcSwap;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use carbide_instrument::Instrumentation;
use carbide_utils::reloading::{ReloadSchedule, Reloading};
use eyre::WrapErr;
use itertools::Itertools;
use jsonwebtoken::jwk::{AlgorithmParameters, EllipticCurve, Jwk, KeyOperations, PublicKeyUse};
use jsonwebtoken::{Algorithm, DecodingKey};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use url::Url;

/// When the cached keys are read again.
struct RefreshSchedule {
    /// Time from a successful read to the next scheduled one.
    interval: Duration,
    /// Time from a failed read to the retry.
    retry_delay: Duration,
    /// Shortest time between two reads. A lookup that fails requests a read,
    /// and a caller needs no valid credential to cause that, so this bounds
    /// the load such callers can place on the issuer.
    min_gap: Duration,
}

/// Keys are re-read every five minutes, so a key the issuer publishes ahead of
/// activating it is known here before any token uses it. A failed read is
/// retried after 30 seconds. A token the cached keys cannot serve requests an
/// earlier read, limited to one every 10 seconds because such a token costs
/// its sender nothing to produce.
const SCHEDULE: RefreshSchedule = RefreshSchedule {
    interval: Duration::from_secs(300),
    retry_delay: Duration::from_secs(30),
    min_gap: Duration::from_secs(10),
};

/// How long a client built from the `jwks_root_ca` bundle serves before a
/// JWKS read checks the bundle for a change, and how soon a failed check is
/// repeated. Shorter than the time between two scheduled reads, so each of
/// them checks.
const ROOT_CA_RELOAD: ReloadSchedule = ReloadSchedule {
    every: Duration::from_secs(60),
    retry: Duration::from_secs(60),
};

/// Bound on establishing the connection to the JWKS endpoint. Counts toward
/// [`FETCH_TIMEOUT`].
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Bound on one whole JWKS read, from connecting through the last body byte.
const FETCH_TIMEOUT: Duration = Duration::from_secs(10);

/// Largest JWKS document accepted, in bytes. An EC public key is a few hundred
/// bytes, so this holds the aggregate of thousands of issuer shards.
const MAX_DOCUMENT_BYTES: usize = 1024 * 1024;

/// The signature algorithms accepted on a token. Every one is asymmetric: the
/// keys come from a public document, so a symmetric algorithm would let anyone
/// who can read that document sign tokens.
pub(super) const ACCEPTED_ALGORITHMS: [Algorithm; 9] = [
    Algorithm::ES256,
    Algorithm::ES384,
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
    Algorithm::EdDSA,
];

/// The algorithms an RSA key can verify.
const RSA_ALGORITHMS: [Algorithm; 6] = [
    Algorithm::RS256,
    Algorithm::RS384,
    Algorithm::RS512,
    Algorithm::PS256,
    Algorithm::PS384,
    Algorithm::PS512,
];

/// The RSA modulus sizes accepted, in bits. A smaller modulus is too weak to
/// vouch for an identity. A larger one is refused to bound the cost of a
/// signature check, which a caller needs no valid credential to cause.
const RSA_MODULUS_BITS: RangeInclusive<usize> = 2048..=4096;

/// The length of an Ed25519 public key, in bytes.
const ED25519_KEY_BYTES: usize = 32;

/// One published signing key.
pub(super) struct VerificationKey {
    pub(super) decoding_key: DecodingKey,
    /// The algorithms a token signed with this key may use: the one the key
    /// declares, or else every algorithm its type and curve allow.
    algorithms: Vec<Algorithm>,
}

/// Why the cache has no key for a token.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum KeyError {
    /// No cached key has the token's key ID.
    Unknown,
    /// No key with that ID permits the token's algorithm.
    AlgorithmNotPermitted,
}

/// Why a JWKS read produced no keys. The cause of a failure is its source, not
/// part of its message.
#[derive(Debug, thiserror::Error)]
enum JwksError {
    #[error("could not read the JWKS document")]
    Http(#[from] reqwest::Error),
    #[error("the JWKS endpoint answered with HTTP status {0}")]
    Status(reqwest::StatusCode),
    #[error("the JWKS document is larger than {MAX_DOCUMENT_BYTES} bytes")]
    TooLarge,
    #[error("the JWKS document is not valid JSON")]
    Parse(#[from] serde_json::Error),
}

/// The usable keys of one JWKS document by key ID. Keys that share an ID are
/// in the order the document lists them.
type PublishedKeys = HashMap<String, Vec<Arc<VerificationKey>>>;

/// The HTTP client JWKS reads are made with.
enum JwksClient {
    /// Trusts the platform's root certificates.
    PlatformRoots(reqwest::Client),
    /// Trusts only the `jwks_root_ca` bundle, and is rebuilt after the bundle
    /// changes, so a rotated bundle needs no restart.
    RootCa(Reloading<reqwest::Client>),
}

/// The issuer's current signing keys by key ID.
///
/// Empty until the first successful read, so every token is rejected until
/// then. A failed read keeps the keys of the last successful one: an issuer
/// outage must not turn into an authentication outage for tokens that are
/// still valid. A successful read replaces them, even with none: publishing
/// no usable key is how an issuer withdraws every key it had published.
pub(super) struct JwksCache {
    url: Url,
    client: JwksClient,
    /// [`SCHEDULE`] outside tests.
    schedule: RefreshSchedule,
    keys: ArcSwap<PublishedKeys>,
    refresh_requested: Notify,
}

impl JwksCache {
    /// Creates an empty cache for the JWKS document at `url`. With `root_ca`
    /// set, only the certificate authorities in that PEM bundle are trusted
    /// to identify the endpoint; a bundle that is unusable now is an error.
    pub(super) fn new(url: Url, root_ca: Option<PathBuf>) -> eyre::Result<Self> {
        let client = match root_ca {
            None => JwksClient::PlatformRoots(http_client(None)?),
            Some(path) => JwksClient::RootCa(Reloading::new(
                [("node_auth.dsx.jwks_root_ca".to_string(), path)],
                ROOT_CA_RELOAD,
                |[bundle]: &[Vec<u8>; 1]| http_client(Some(bundle)),
                |_, failure| {
                    if let Some(error) = failure {
                        tracing::warn!(
                            target: "node_auth",
                            %error,
                            "node-auth: could not reload the DSX root CA bundle; keeping the previous one"
                        );
                    }
                },
            )?),
        };
        Ok(Self {
            url,
            client,
            schedule: SCHEDULE,
            keys: ArcSwap::default(),
            refresh_requested: Notify::new(),
        })
    }

    /// Returns the key published under `kid` for a token signed with
    /// `algorithm`. An issuer can publish keys of different types under one
    /// `kid`, so the algorithm takes part in the choice; of several keys that
    /// permit it, the first published is returned. A failure requests an
    /// early refresh, because the issuer may have rotated the key or changed
    /// its algorithm since the last one.
    pub(super) fn key(
        &self,
        kid: &str,
        algorithm: Algorithm,
    ) -> Result<Arc<VerificationKey>, KeyError> {
        let key = match self.keys.load().get(kid) {
            None => Err(KeyError::Unknown),
            Some(published) => published
                .iter()
                .find(|key| key.algorithms.contains(&algorithm))
                .cloned()
                .ok_or(KeyError::AlgorithmNotPermitted),
        };
        if key.is_err() {
            self.refresh_requested.notify_one();
        }
        key
    }

    /// Keeps the cached keys current until `cancel_token` is cancelled.
    pub(super) async fn run(
        self: Arc<Self>,
        instrumentation: Instrumentation,
        cancel_token: CancellationToken,
    ) {
        loop {
            let started = Instant::now();
            let Some(result) = cancel_token.run_until_cancelled(self.refresh()).await else {
                return;
            };
            let succeeded = result.is_ok();
            // Recorded here and not through `red::instrumented`, so that the
            // failure is logged under the target every node-auth message uses.
            carbide_instrument::red::record(
                &instrumentation,
                "dsx_identity",
                "fetch_jwks",
                if succeeded { "ok" } else { "error" },
                started.elapsed().as_secs_f64() * 1_000.0,
            );
            if let Err(error) = result {
                tracing::warn!(
                    target: "node_auth",
                    // With its causes: `reqwest` reports only that a request
                    // failed. Why, such as a server certificate the root CA
                    // bundle does not cover, is further down the chain.
                    error = format!("{:#}", eyre::Report::new(error)),
                    "node-auth: could not refresh DSX signing keys; keeping the previous ones"
                );
            }
            if !self.next_refresh(&cancel_token, succeeded).await {
                return;
            }
        }
    }

    /// Waits until the next read is due: `interval` after a read that
    /// succeeded or `retry_delay` after one that failed, or earlier once a
    /// lookup has requested a read, though never within `min_gap` of the
    /// previous one.
    ///
    /// Returns `false` if `cancel_token` is cancelled first.
    async fn next_refresh(
        &self,
        cancel_token: &CancellationToken,
        previous_succeeded: bool,
    ) -> bool {
        let scheduled = tokio::time::sleep(if previous_succeeded {
            self.schedule.interval
        } else {
            self.schedule.retry_delay
        });
        // `Notify` keeps one permit, so a request made while the previous read
        // was running is still seen here, and any number of requests made
        // during the gap collapse into a single read.
        let on_request = async {
            tokio::time::sleep(self.schedule.min_gap).await;
            self.refresh_requested.notified().await;
        };
        let due = async {
            tokio::select! {
                () = scheduled => {}
                () = on_request => {}
            }
        };
        cancel_token.run_until_cancelled(due).await.is_some()
    }

    /// Reads the JWKS document and replaces the cached keys with the usable
    /// ones it holds.
    async fn refresh(&self) -> Result<(), JwksError> {
        let client = match &self.client {
            JwksClient::PlatformRoots(client) => client.clone(),
            JwksClient::RootCa(client) => client.current(),
        };
        let mut response = client.get(self.url.clone()).send().await?;
        if !response.status().is_success() {
            return Err(JwksError::Status(response.status()));
        }
        let mut document = Vec::new();
        while let Some(chunk) = response.chunk().await? {
            if document.len() + chunk.len() > MAX_DOCUMENT_BYTES {
                return Err(JwksError::TooLarge);
            }
            document.extend_from_slice(&chunk);
        }

        let keys = usable_keys(&document)?;
        if keys.is_empty() {
            // Still the issuer's answer, and not a failed read: keeping the
            // previous keys here would leave a withdrawn key trusted for as
            // long as the document stays empty.
            tracing::warn!(
                target: "node_auth",
                "node-auth: the DSX JWKS document has no usable signing key; rejecting every DSX token"
            );
        }
        let previous = self.keys.load();
        if keys.len() != previous.len() || keys.keys().any(|kid| !previous.contains_key(kid)) {
            tracing::info!(
                target: "node_auth",
                signing_key_count = keys.values().map(Vec::len).sum::<usize>(),
                "node-auth: DSX signing key IDs changed"
            );
        }
        self.keys.store(Arc::new(keys));
        Ok(())
    }
}

/// Builds the client for JWKS reads. It follows no redirects and speaks only
/// HTTPS, so the keys can come from nowhere but the configured endpoint. With
/// `root_ca_bundle`, it trusts only the certificate authorities in that PEM
/// bundle.
fn http_client(root_ca_bundle: Option<&[u8]>) -> eyre::Result<reqwest::Client> {
    let mut builder = reqwest::Client::builder()
        .https_only(true)
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(CONNECT_TIMEOUT)
        .timeout(FETCH_TIMEOUT);
    if let Some(bundle) = root_ca_bundle {
        let certificates = reqwest::Certificate::from_pem_bundle(bundle)
            .wrap_err("node_auth.dsx.jwks_root_ca is not a PEM certificate bundle")?;
        eyre::ensure!(
            !certificates.is_empty(),
            "node_auth.dsx.jwks_root_ca contains no certificates"
        );
        builder = builder.tls_certs_only(certificates);
    }
    builder.build().wrap_err("could not build the JWKS client")
}

/// Extracts the keys of a JWKS document that can verify tokens.
///
/// Keys are read one at a time. The document can aggregate the keys of many
/// issuer shards, and one this build cannot parse must not cost the others.
/// Keys that share a `kid` are all kept, in document order.
fn usable_keys(document: &[u8]) -> Result<PublishedKeys, JwksError> {
    #[derive(serde::Deserialize)]
    struct Document {
        keys: Vec<serde_json::Value>,
    }

    let document: Document = serde_json::from_slice(document)?;
    Ok(document
        .keys
        .into_iter()
        .filter_map(|jwk| serde_json::from_value::<Jwk>(jwk).ok())
        .filter_map(|jwk| verification_key(&jwk))
        .map(|(kid, key)| (kid, Arc::new(key)))
        .into_group_map())
}

/// Returns `jwk` as a verification key with its `kid`, or `None` for a key
/// that must not verify tokens: one without a `kid`, one published for
/// another use, one of a type, curve, or size that is not accepted, or one
/// that declares an algorithm its type does not allow.
///
/// Whether the key material works is not checked here. A key the verifier
/// cannot use, such as an EC key that is not a point on its curve, fails the
/// signature check of every token that names it.
fn verification_key(jwk: &Jwk) -> Option<(String, VerificationKey)> {
    let kid = jwk.common.key_id.clone()?;
    if !matches!(
        jwk.common.public_key_use,
        None | Some(PublicKeyUse::Signature)
    ) {
        return None;
    }
    if let Some(operations) = &jwk.common.key_operations
        && !operations.contains(&KeyOperations::Verify)
    {
        return None;
    }

    let allowed: &[Algorithm] = match &jwk.algorithm {
        AlgorithmParameters::EllipticCurve(key) => match key.curve {
            EllipticCurve::P256 => &[Algorithm::ES256],
            EllipticCurve::P384 => &[Algorithm::ES384],
            _ => return None,
        },
        AlgorithmParameters::RSA(key) => {
            let modulus = URL_SAFE_NO_PAD.decode(&key.n).ok()?;
            if !RSA_MODULUS_BITS.contains(&bit_length(&modulus)) {
                return None;
            }
            &RSA_ALGORITHMS
        }
        AlgorithmParameters::OctetKeyPair(key) => {
            // The verifier takes the first 32 bytes of the key without a
            // check of its length: it panics on a shorter key and would
            // verify with part of a longer one.
            let public_key = URL_SAFE_NO_PAD.decode(&key.x).ok()?;
            if key.curve != EllipticCurve::Ed25519 || public_key.len() != ED25519_KEY_BYTES {
                return None;
            }
            &[Algorithm::EdDSA]
        }
        // A symmetric key in a public document is a secret anyone can read.
        AlgorithmParameters::OctetKey(_) => return None,
        // A key type this build does not know.
        _ => return None,
    };
    let algorithms = match jwk.common.key_algorithm {
        None => allowed.to_vec(),
        Some(declared) => {
            let declared = Algorithm::from_str(&declared.to_string()).ok()?;
            if !allowed.contains(&declared) {
                return None;
            }
            vec![declared]
        }
    };
    Some((
        kid,
        VerificationKey {
            decoding_key: DecodingKey::from_jwk(jwk).ok()?,
            algorithms,
        },
    ))
}

/// The number of significant bits in a big-endian unsigned integer.
fn bit_length(big_endian: &[u8]) -> usize {
    let Some(first) = big_endian.iter().position(|byte| *byte != 0) else {
        return 0;
    };
    (big_endian.len() - first) * 8 - big_endian[first].leading_zeros() as usize
}

#[cfg(test)]
pub(super) mod test_support {
    use jsonwebtoken::EncodingKey;

    use super::*;

    /// A signing key with the public half an issuer would publish for it.
    pub(in crate::dsx_node_auth) struct IssuerKey {
        pub(in crate::dsx_node_auth) kid: String,
        pub(in crate::dsx_node_auth) algorithm: Algorithm,
        pub(in crate::dsx_node_auth) encoding_key: EncodingKey,
        pub(in crate::dsx_node_auth) jwk: serde_json::Value,
    }

    impl IssuerKey {
        /// Generates an ES256 key published under `kid`.
        pub(in crate::dsx_node_auth) fn generate(kid: &str) -> Self {
            Self::generate_for(kid, Algorithm::ES256)
        }

        /// Generates a key for `algorithm`, one of ES256, ES384, or EdDSA,
        /// published under `kid`.
        pub(in crate::dsx_node_auth) fn generate_for(kid: &str, algorithm: Algorithm) -> Self {
            let key_pair = rcgen::KeyPair::generate_for(match algorithm {
                Algorithm::ES256 => &rcgen::PKCS_ECDSA_P256_SHA256,
                Algorithm::ES384 => &rcgen::PKCS_ECDSA_P384_SHA384,
                Algorithm::EdDSA => &rcgen::PKCS_ED25519,
                other => panic!("no test key generator for {other:?}"),
            })
            .expect("test key generates");
            let pem = key_pair.serialize_pem();
            let (encoding_key, mut jwk) = if algorithm == Algorithm::EdDSA {
                // `Jwk::from_encoding_key` takes an Ed25519 key only when its
                // PKCS #8 encoding is 48 bytes long, and `rcgen` writes a
                // longer one.
                (
                    EncodingKey::from_ed_pem(pem.as_bytes()).expect("test key parses"),
                    serde_json::json!({
                        "kty": "OKP",
                        "crv": "Ed25519",
                        "alg": "EdDSA",
                        "x": URL_SAFE_NO_PAD.encode(key_pair.public_key_raw()),
                    }),
                )
            } else {
                let encoding_key =
                    EncodingKey::from_ec_pem(pem.as_bytes()).expect("test key parses");
                let jwk = serde_json::to_value(
                    Jwk::from_encoding_key(&encoding_key, algorithm)
                        .expect("test key has a public JWK"),
                )
                .expect("test JWK serializes");
                (encoding_key, jwk)
            };
            jwk["kid"] = kid.into();
            Self {
                kid: kid.to_string(),
                algorithm,
                encoding_key,
                jwk,
            }
        }
    }

    impl JwksCache {
        /// A cache for the plain-HTTP JWKS document at `url`, refreshed on
        /// `schedule`.
        pub(super) fn over_http(url: &str, schedule: RefreshSchedule) -> Self {
            Self {
                url: Url::parse(url).expect("test URL parses"),
                client: JwksClient::PlatformRoots(reqwest::Client::new()),
                schedule,
                keys: ArcSwap::default(),
                refresh_requested: Notify::new(),
            }
        }

        /// A cache holding `keys` that is never refreshed.
        pub(in crate::dsx_node_auth) fn holding(keys: &[&IssuerKey]) -> Self {
            let cache = Self::over_http("http://issuer.invalid/jwks.json", SCHEDULE);
            let document = serde_json::json!({
                "keys": keys.iter().map(|key| key.jwk.clone()).collect::<Vec<_>>(),
            });
            cache.keys.store(Arc::new(
                usable_keys(document.to_string().as_bytes()).expect("the test document parses"),
            ));
            cache
        }
    }
}

#[cfg(test)]
mod tests {
    use carbide_instrument::testing::MetricsCapture;
    use carbide_test_support::Outcome::*;
    use carbide_test_support::{scenarios, value_scenarios};
    use futures::FutureExt as _;

    use super::test_support::IssuerKey;
    use super::*;

    /// The key IDs of a document holding `keys` that would verify tokens, each
    /// with the algorithms it permits.
    fn usable(keys: Vec<serde_json::Value>) -> Vec<(String, Vec<Algorithm>)> {
        let document = serde_json::json!({"keys": keys});
        let mut usable: Vec<_> = usable_keys(document.to_string().as_bytes())
            .expect("the test document parses")
            .into_iter()
            .flat_map(|(kid, keys)| {
                keys.into_iter()
                    .map(move |key| (kid.clone(), key.algorithms.clone()))
            })
            .collect();
        usable.sort_by(|a, b| a.0.cmp(&b.0));
        usable
    }

    fn with(jwk: &serde_json::Value, field: &str, value: serde_json::Value) -> serde_json::Value {
        let mut jwk = jwk.clone();
        jwk[field] = value;
        jwk
    }

    fn without(jwk: &serde_json::Value, field: &str) -> serde_json::Value {
        let mut jwk = jwk.clone();
        jwk.as_object_mut()
            .expect("a JWK is an object")
            .remove(field);
        jwk
    }

    /// An RSA public JWK whose modulus has `modulus_bits` significant bits.
    /// Only its shape matters here: no token is verified with it.
    fn rsa_jwk(kid: &str, modulus_bits: usize) -> serde_json::Value {
        let mut modulus = vec![0xff_u8; modulus_bits.div_ceil(8)];
        modulus[0] >>= (8 - modulus_bits % 8) % 8;
        serde_json::json!({
            "kty": "RSA",
            "kid": kid,
            "n": URL_SAFE_NO_PAD.encode(modulus),
            "e": "AQAB",
        })
    }

    #[test]
    fn each_key_type_permits_only_its_own_algorithms() {
        let p256 = IssuerKey::generate_for("k", Algorithm::ES256).jwk;
        let p384 = IssuerKey::generate_for("k", Algorithm::ES384).jwk;
        let ed25519 = IssuerKey::generate_for("k", Algorithm::EdDSA).jwk;
        let rsa = rsa_jwk("k", 2048);
        let only = |algorithms: &[Algorithm]| vec![("k".to_string(), algorithms.to_vec())];

        value_scenarios!(
            run = |jwk: serde_json::Value| usable(vec![jwk]);

            "the algorithm follows from the key when it declares none" {
                without(&p256, "alg") => only(&[Algorithm::ES256]),
                without(&p384, "alg") => only(&[Algorithm::ES384]),
                without(&ed25519, "alg") => only(&[Algorithm::EdDSA]),
                rsa.clone() => only(&RSA_ALGORITHMS),
                rsa_jwk("k", 4096) => only(&RSA_ALGORITHMS),
            }

            "a declared algorithm narrows the key to it" {
                p256.clone() => only(&[Algorithm::ES256]),
                with(&rsa, "alg", "PS256".into()) => only(&[Algorithm::PS256]),
            }

            "a declared algorithm the key type does not allow" {
                with(&p256, "alg", "ES384".into()) => vec![],
                with(&p256, "alg", "HS256".into()) => vec![],
                with(&rsa, "alg", "ES256".into()) => vec![],
            }

            "a curve or size that is not accepted" {
                with(&p256, "crv", "P-521".into()) => vec![],
                with(&ed25519, "x", "AA".into()) => vec![],
                rsa_jwk("k", 2047) => vec![],
                rsa_jwk("k", 4097) => vec![],
            }

            "material that is not base64url" {
                with(&p256, "x", "!".into()) => vec![],
            }
        );
    }

    #[test]
    fn only_keys_published_for_verifying_are_used() {
        let good = IssuerKey::generate("good");
        let other = IssuerKey::generate("other");
        let kids = |keys: Vec<serde_json::Value>| {
            usable(keys)
                .into_iter()
                .map(|(kid, _)| kid)
                .collect::<Vec<_>>()
        };
        let good_jwk = || good.jwk.clone();
        let good_only = || vec!["good".to_string()];
        let both = || vec!["good".to_string(), "other".to_string()];
        let symmetric = || serde_json::json!({"kty": "oct", "kid": "shared", "k": "c2VjcmV0"});

        value_scenarios!(
            run = |keys: Vec<serde_json::Value>| kids(keys);

            "published for verifying" {
                vec![good_jwk(), other.jwk.clone()] => both(),
                vec![good_jwk(), with(&other.jwk, "use", "sig".into())] => both(),
                vec![good_jwk(), with(&other.jwk, "key_ops", serde_json::json!(["verify"]))] => both(),
            }

            "a key that must not verify tokens is skipped, not fatal" {
                vec![good_jwk(), without(&other.jwk, "kid")] => good_only(),
                vec![good_jwk(), with(&other.jwk, "use", "enc".into())] => good_only(),
                vec![good_jwk(), with(&other.jwk, "key_ops", serde_json::json!(["sign"]))] => good_only(),
                vec![good_jwk(), symmetric()] => good_only(),
                vec![good_jwk(), serde_json::json!({"kty": "future", "kid": "new"})] => good_only(),
            }

            "a document with nothing usable holds no keys, and is not refused" {
                vec![] => vec![],
                vec![symmetric()] => vec![],
            }
        );
    }

    /// An issuer can publish keys of different types under one `kid` as
    /// alternatives, and each has to verify its own tokens. A `kid` repeated
    /// for the same algorithm is a mistake, and the first key published
    /// keeps it.
    #[test]
    fn keys_sharing_a_kid_are_chosen_by_algorithm_then_by_document_order() {
        let first = IssuerKey::generate_for("shared", Algorithm::ES256);
        let repeated = IssuerKey::generate_for("shared", Algorithm::ES256);
        let other_type = IssuerKey::generate_for("shared", Algorithm::ES384);
        // The key of another type comes first, so a lookup that ignored the
        // algorithm would stop there.
        let cache = JwksCache::holding(&[&other_type, &first, &repeated]);
        // Whether the key chosen for a token `issuer` signs verifies it.
        let verifies_token_of = |issuer: &IssuerKey| {
            let key = cache
                .key("shared", issuer.algorithm)
                .expect("a key under the kid permits the algorithm");
            let token = jsonwebtoken::encode(
                &jsonwebtoken::Header::new(issuer.algorithm),
                &serde_json::json!({"exp": u64::MAX / 2}),
                &issuer.encoding_key,
            )
            .expect("token encodes");
            jsonwebtoken::decode::<serde_json::Value>(
                &token,
                &key.decoding_key,
                &jsonwebtoken::Validation::new(issuer.algorithm),
            )
            .is_ok()
        };

        value_scenarios!(
            run = verifies_token_of;

            "a key of each type is chosen by the token's algorithm" {
                &other_type => true,
                &first => true,
            }

            "a second key for the same algorithm is never chosen" {
                &repeated => false,
            }
        );
    }

    /// A lookup the cache cannot serve asks for an early read, whether the
    /// key is missing or its algorithm changed under the same `kid`.
    #[test]
    fn a_lookup_the_cache_cannot_serve_requests_an_early_refresh() {
        let key = IssuerKey::generate("known");
        let cache = JwksCache::holding(&[&key]);
        // A request leaves one permit, which the next `notified` takes.
        let requested = || cache.refresh_requested.notified().now_or_never().is_some();

        assert!(cache.key("known", Algorithm::ES256).is_ok());
        assert!(!requested(), "a served lookup needs no refresh");

        assert_eq!(
            cache.key("rotated", Algorithm::ES256).err(),
            Some(KeyError::Unknown)
        );
        assert!(requested());

        assert_eq!(
            cache.key("known", Algorithm::ES384).err(),
            Some(KeyError::AlgorithmNotPermitted)
        );
        assert!(requested());
    }

    /// The task reads on its schedule, and sooner when a lookup asks. A caller
    /// needs no valid credential to make a lookup fail, so however many reads
    /// such callers request, the issuer sees one per `min_gap`.
    #[tokio::test(start_paused = true)]
    async fn the_wait_for_the_next_read_follows_the_schedule_and_requests() {
        let cache = JwksCache::over_http("http://issuer.invalid/jwks.json", SCHEDULE);
        let cancel_token = CancellationToken::new();
        // How long the task waits for its next read, on the paused clock.
        let wait = async |previous_succeeded: bool| {
            let started = tokio::time::Instant::now();
            assert!(cache.next_refresh(&cancel_token, previous_succeeded).await);
            started.elapsed()
        };

        assert_eq!(wait(true).await, SCHEDULE.interval);
        assert_eq!(wait(false).await, SCHEDULE.retry_delay);

        for _ in 0..5 {
            assert!(cache.key("unpublished", Algorithm::ES256).is_err());
        }
        assert_eq!(wait(true).await, SCHEDULE.min_gap);
        assert_eq!(
            wait(true).await,
            SCHEDULE.interval,
            "the read they caused consumed all five requests"
        );

        cancel_token.cancel();
        assert!(
            !cache.next_refresh(&cancel_token, true).await,
            "cancellation ends the wait"
        );
    }

    /// A read that fails for any reason leaves the previous keys in place. A
    /// read that succeeds replaces them, even when the issuer has withdrawn
    /// every key.
    #[tokio::test]
    async fn a_failed_read_keeps_the_previous_keys() {
        let old = IssuerKey::generate("old");
        let new = IssuerKey::generate("new");
        let mut server = mockito::Server::new_async().await;
        let cache = JwksCache::over_http(&format!("{}/jwks.json", server.url()), SCHEDULE);
        let has = |kid: &str| cache.keys.load().contains_key(kid);

        let published = server
            .mock("GET", "/jwks.json")
            .with_body(serde_json::json!({"keys": [old.jwk]}).to_string())
            .create_async()
            .await;
        cache.refresh().await.expect("the first read succeeds");
        assert!(has("old"));
        published.remove_async().await;

        let failures = [
            (500, String::new()),
            (200, "not json".to_string()),
            (200, "x".repeat(MAX_DOCUMENT_BYTES + 1)),
        ];
        for (status, body) in failures {
            let failing = server
                .mock("GET", "/jwks.json")
                .with_status(status)
                .with_body(&body)
                .create_async()
                .await;
            cache
                .refresh()
                .await
                .expect_err("a bad response is an error");
            assert!(has("old"), "status {status} must keep the previous keys");
            failing.remove_async().await;
        }

        let rotated = server
            .mock("GET", "/jwks.json")
            .with_body(serde_json::json!({"keys": [new.jwk]}).to_string())
            .create_async()
            .await;
        cache.refresh().await.expect("the rotated read succeeds");
        assert!(has("new") && !has("old"));
        rotated.remove_async().await;

        server
            .mock("GET", "/jwks.json")
            .with_body(serde_json::json!({"keys": []}).to_string())
            .create_async()
            .await;
        cache
            .refresh()
            .await
            .expect("a read that finds no key succeeds");
        assert!(
            cache.keys.load().is_empty(),
            "a withdrawn key must not stay trusted"
        );
    }

    /// Drives the task the API runs. The scheduled interval is an hour, so
    /// each key can only arrive the way the test says it does.
    #[tokio::test]
    async fn the_refresh_task_reads_at_startup_retries_and_follows_a_rotation() {
        async fn eventually(what: &str, condition: impl Fn() -> bool) {
            let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
            while !condition() {
                assert!(tokio::time::Instant::now() < deadline, "timed out: {what}");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }

        let old = IssuerKey::generate("old");
        let new = IssuerKey::generate("new");
        let mut server = mockito::Server::new_async().await;
        let cache = Arc::new(JwksCache::over_http(
            &format!("{}/jwks.json", server.url()),
            RefreshSchedule {
                interval: Duration::from_secs(3600),
                retry_delay: Duration::from_millis(20),
                min_gap: Duration::from_millis(20),
            },
        ));
        let has = |kid: &str| cache.keys.load().contains_key(kid);

        // The first read fails, so only the retry can deliver the key.
        let unavailable = server
            .mock("GET", "/jwks.json")
            .with_status(503)
            .expect_at_least(1)
            .create_async()
            .await;
        let metrics = MetricsCapture::owned();
        let cancel_token = CancellationToken::new();
        let task = tokio::spawn(
            cache
                .clone()
                .run(metrics.instrumentation().clone(), cancel_token.clone()),
        );
        eventually("the startup read", || unavailable.matched()).await;
        unavailable.remove_async().await;
        let published = server
            .mock("GET", "/jwks.json")
            .with_body(serde_json::json!({"keys": [old.jwk]}).to_string())
            .create_async()
            .await;
        eventually("the retry after a failed read", || has("old")).await;

        // The issuer rotates. Only the lookup's request can deliver the key.
        published.remove_async().await;
        server
            .mock("GET", "/jwks.json")
            .with_body(serde_json::json!({"keys": [new.jwk]}).to_string())
            .create_async()
            .await;
        assert_eq!(
            cache.key("new", Algorithm::ES256).err(),
            Some(KeyError::Unknown)
        );
        eventually("the read a missed lookup requested", || has("new")).await;

        cancel_token.cancel();
        tokio::time::timeout(Duration::from_secs(10), task)
            .await
            .expect("the task stops when cancelled")
            .expect("the task does not panic");

        // Every read is recorded with how it ended: the failed startup read,
        // then at least the two that delivered a key.
        let reads = |outcome: &str| {
            metrics.histogram_count_delta(
                "carbide_external_call_duration_milliseconds",
                &[
                    ("backend", "dsx_identity"),
                    ("operation", "fetch_jwks"),
                    ("outcome", outcome),
                ],
            )
        };
        assert!(reads("error") >= 1, "failed reads: {}", reads("error"));
        assert!(reads("ok") >= 2, "successful reads: {}", reads("ok"));
    }

    /// The production client refuses anything but HTTPS before a request
    /// leaves, so a misconfigured endpoint cannot hand the API its keys in
    /// the clear.
    #[tokio::test]
    async fn the_production_client_sends_nothing_over_plain_http() {
        let mut server = mockito::Server::new_async().await;
        let never_called = server
            .mock("GET", "/jwks.json")
            .expect(0)
            .create_async()
            .await;
        let cache = JwksCache::new(
            Url::parse(&format!("{}/jwks.json", server.url())).expect("test URL parses"),
            None,
        )
        .expect("the client builds");

        let error = cache.refresh().await.expect_err("plain HTTP is refused");

        // Rendered as the task logs it: the cause is all that tells an
        // operator why the read failed.
        let logged = format!("{:#}", eyre::Report::new(error));
        assert!(logged.ends_with(": URL scheme is not allowed"), "{logged}");
        never_called.assert_async().await;
    }

    #[test]
    fn an_unusable_root_ca_bundle_is_an_error_when_the_cache_is_created() {
        let dir = tempfile::tempdir().expect("tempdir");
        let write = |name: &str, contents: &str| {
            let path = dir.path().join(name);
            std::fs::write(&path, contents).expect("write");
            path
        };
        let certificate = rcgen::CertificateParams::default()
            .self_signed(&rcgen::KeyPair::generate().expect("key"))
            .expect("certificate")
            .pem();
        let url = || Url::parse("https://issuer.invalid/jwks.json").expect("test URL parses");

        scenarios!(
            run = |root_ca: Option<PathBuf>| JwksCache::new(url(), root_ca).map(drop).map_err(drop);

            "usable" {
                None => Yields(()),
                Some(write("ca.pem", &certificate)) => Yields(()),
            }

            "unusable" {
                Some(dir.path().join("missing.pem")) => Fails,
                Some(write("empty.pem", "")) => Fails,
                Some(write("key.pem", &rcgen::KeyPair::generate().expect("key").serialize_pem())) => Fails,
            }
        );
    }
}
