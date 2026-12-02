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

use std::ops::Add;
use std::sync::Arc;
use std::time::{Duration, Instant};

use ::rpc::carbide_tls_client::{self, ApiConfig, CarbideClientConfig};
use ::rpc::forge as rpc;
use carbide_host_support::registration;
use carbide_instrument::{Event, Outcome};
use carbide_tls::client_config::{ClientCert, MAX_CERT_RENEWAL_TIME_SECS};
use carbide_tls::default as tls_default;
use eyre::Context;
use rand::RngExt;

/// Certificates are renewed between in these 2 time intervals
const MIN_CERT_RENEWAL_TIME_SECS: u64 = 5 * 24 * 60 * 60; // 5 days

const MIN_CERT_RENEWAL_FAILURE_TIME_SECS: u64 = 60; // 1 min
const MAX_CERT_RENEWAL_FAILURE_TIME_SECS: u64 = 5 * 60; // 5min

/// Caps a renewal delay at two thirds of the current certificate's remaining lifetime.
///
/// The 5-7 day window assumes the certificate outlives it. A certificate issued with a shorter
/// lifetime (a PKI role with a 72 h maximum TTL, say), or one with little left when the renewer
/// starts (a machine that was powered off for weeks), would otherwise expire before the next
/// renewal, and an expired certificate can no longer authenticate the renewal call. `None` (no
/// certificate on disk, or one that does not parse) keeps the delay; an expired certificate
/// gives 0.
fn capped_by_expiry(delay_secs: u64, now_unix_secs: i64, not_after_unix_secs: Option<i64>) -> u64 {
    match not_after_unix_secs {
        Some(not_after) => {
            let remaining = u64::try_from(not_after.saturating_sub(now_unix_secs)).unwrap_or(0);
            delay_secs.min(remaining / 3 * 2)
        }
        None => delay_secs,
    }
}

fn now_unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

// write_certs uses the override path or the default one, which can differ from client_config's.
fn renewed_cert_expiry(
    client_config: &CarbideClientConfig,
    override_client_cert: Option<&ClientCert>,
) -> Option<i64> {
    let written = override_client_cert.cloned().unwrap_or_else(|| ClientCert {
        cert_path: tls_default::CLIENT_CERT.to_string(),
        key_path: tls_default::CLIENT_KEY.to_string(),
    });
    CarbideClientConfig {
        client_cert: Some(written),
        ..client_config.clone()
    }
    .client_cert_expiry()
}

/// A client-certificate renewal ran to completion, successfully or not. A
/// call that finds the renewal window still closed neither counts nor logs.
///
/// One client-certificate renewal attempt. Both cases move the same counter
/// and both schedule the next attempt; only a failure has an error to report.
#[derive(Event)]
#[event(
    event_name = "cert_renewal_completed",
    metric_name = "carbide_certs_renewals_total",
    component = "carbide-certs",
    metric = counter,
    describe = "Number of client certificate renewal attempts, by outcome",
    labels(outcome: Outcome),
)]
enum CertRenewalCompleted {
    #[event(labels(outcome = Ok), log = info, message = "Client certificate renewal completed")]
    Succeeded {
        /// Seconds until the next renewal attempt.
        #[context]
        next_attempt_in_secs: u64,
    },

    #[event(labels(outcome = Error), log = error, message = "Client certificate renewal completed")]
    Failed {
        /// The failure's error chain.
        #[context]
        error: String,
        /// Seconds until the next renewal attempt.
        #[context]
        next_attempt_in_secs: u64,
    },
}

pub struct ClientCertRenewer {
    instrumentation: carbide_instrument::Instrumentation,
    cert_renewal_time: std::time::Instant,
    forge_api_server: String,
    client_config: Arc<CarbideClientConfig>,
}

impl ClientCertRenewer {
    /// Creates renewal state whose completion Events use the supplied destination.
    /// Retain its provider while renewals can run.
    pub fn new(
        forge_api_server: String,
        client_config: Arc<CarbideClientConfig>,
        instrumentation: carbide_instrument::Instrumentation,
    ) -> Self {
        let cert_renewal_period = capped_by_expiry(
            rand::rng().random_range(MIN_CERT_RENEWAL_TIME_SECS..MAX_CERT_RENEWAL_TIME_SECS),
            now_unix_secs(),
            client_config.client_cert_expiry(),
        );
        let cert_renewal_time = Instant::now().add(Duration::from_secs(cert_renewal_period));

        Self {
            instrumentation,
            cert_renewal_time,
            forge_api_server,
            client_config,
        }
    }

    /// Renews Client certificates once a certain timeframe has elapsed
    pub async fn renew_certificates_if_necessary(
        &mut self,
        override_client_cert: Option<&ClientCert>,
    ) {
        let now = std::time::Instant::now();
        if now > self.cert_renewal_time {
            let result = self.renew_certificates(override_client_cert).await;
            // A success counts from completion, when the expiry cap below is measured. A failure
            // counts from the attempt start, so a slow failed call doesn't delay its retry.
            let counted_from = if result.is_ok() { Instant::now() } else { now };
            let cert_renewal_period = match &result {
                // The new certificate is on disk now, so its expiry bounds the next renewal.
                Ok(()) => capped_by_expiry(
                    rand::rng()
                        .random_range(MIN_CERT_RENEWAL_TIME_SECS..MAX_CERT_RENEWAL_TIME_SECS),
                    now_unix_secs(),
                    renewed_cert_expiry(&self.client_config, override_client_cert),
                ),
                Err(_) => rand::rng().random_range(
                    MIN_CERT_RENEWAL_FAILURE_TIME_SECS..MAX_CERT_RENEWAL_FAILURE_TIME_SECS,
                ),
            };
            self.instrumentation.emit(match result.err() {
                None => CertRenewalCompleted::Succeeded {
                    next_attempt_in_secs: cert_renewal_period,
                },
                Some(err) => CertRenewalCompleted::Failed {
                    error: format!("{err:#}"),
                    next_attempt_in_secs: cert_renewal_period,
                },
            });
            self.cert_renewal_time = counted_from.add(Duration::from_secs(cert_renewal_period));
        }
    }

    /// Enforces cert renewal on the next renew_certificates_if_necessary call
    pub fn renew_on_next_check(&mut self) {
        self.cert_renewal_time = std::time::Instant::now();
    }

    async fn renew_certificates(
        &mut self,
        override_client_cert: Option<&ClientCert>,
    ) -> Result<(), eyre::Report> {
        tracing::info!("Trying to renew TLS client certificates");
        let mut client = carbide_tls_client::CarbideTlsClient::retry_build(&ApiConfig::new(
            &self.forge_api_server,
            &self.client_config,
        ))
        .await
        .wrap_err("renew_certificates: failed to build forge API server client")?;

        let request = tonic::Request::new(rpc::MachineCertificateRenewRequest {});
        let machine_certificate_result = client
            .renew_machine_certificate(request)
            .await
            .wrap_err("renew_certificates: error while executing the renew_certificates gRPC call")?
            .into_inner();

        tracing::info!("Received new machine certificate. Attempting to write to disk.");
        registration::write_certs(
            machine_certificate_result.machine_certificate,
            override_client_cert,
        )
        .await
        .wrap_err("renew_certificates: failed to write certs to disk")?;

        Ok(())
    }
}

#[cfg(test)]
mod tests {

    use carbide_instrument::testing::{CapturedLog, MetricsCapture, capture_logs};

    use super::*;

    fn field<'a>(log: &'a CapturedLog, name: &str) -> Option<&'a str> {
        log.fields
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }

    /// A completed renewal logs the completion at INFO -- with the next
    /// renewal window as context -- and moves only the `outcome="ok"` series.
    #[test]
    fn successful_renewal_logs_info_and_counts_ok() {
        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            metrics
                .instrumentation()
                .emit(CertRenewalCompleted::Succeeded {
                    next_attempt_in_secs: 432_000,
                });
        });

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, tracing::Level::INFO);
        assert_eq!(logs[0].message, "Client certificate renewal completed");
        assert_eq!(field(&logs[0], "outcome"), Some("ok"));
        assert_eq!(field(&logs[0], "next_attempt_in_secs"), Some("432000"));
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "ok")]),
            1.0
        );
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "error")]),
            0.0
        );
    }

    /// A failed renewal logs the completion at ERROR -- with the error chain
    /// and the retry window as context -- and moves only the
    /// `outcome="error"` series.
    #[test]
    fn failed_renewal_logs_error_and_counts_error() {
        let metrics = MetricsCapture::owned();
        let logs = capture_logs(|| {
            metrics
                .instrumentation()
                .emit(CertRenewalCompleted::Failed {
                    error: "renew_certificates: deadline exceeded".to_string(),
                    next_attempt_in_secs: 90,
                });
        });

        assert_eq!(logs.len(), 1);
        assert_eq!(logs[0].level, tracing::Level::ERROR);
        assert_eq!(logs[0].message, "Client certificate renewal completed");
        assert_eq!(field(&logs[0], "outcome"), Some("error"));
        assert_eq!(
            field(&logs[0], "error"),
            Some("renew_certificates: deadline exceeded")
        );
        assert_eq!(field(&logs[0], "next_attempt_in_secs"), Some("90"));
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "error")]),
            1.0
        );
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "ok")]),
            0.0
        );
    }

    /// A short-lived certificate is renewed at two thirds of its remaining lifetime; a long-lived
    /// one keeps the 5-7 day window; an expired one is renewed now; an unreadable one keeps the
    /// window.
    #[test]
    fn renewal_delay_never_outlives_the_certificate() {
        const HOUR: u64 = 60 * 60;
        let now = 1_800_000_000_i64;
        let five_days = MIN_CERT_RENEWAL_TIME_SECS;
        let in_secs = |secs: u64| Some(now + i64::try_from(secs).unwrap());

        // 72 h certificate: renew after 48 h, not after 5 days.
        assert_eq!(
            capped_by_expiry(five_days, now, in_secs(72 * HOUR)),
            48 * HOUR
        );
        // 30-day certificate: the 5-7 day window is already well inside it.
        assert_eq!(
            capped_by_expiry(five_days, now, in_secs(30 * 24 * HOUR)),
            five_days
        );
        // Expired, or expiring this second: renew right away.
        assert_eq!(capped_by_expiry(five_days, now, Some(now - 10)), 0);
        assert_eq!(capped_by_expiry(five_days, now, Some(now)), 0);
        // No readable certificate: keep the window.
        assert_eq!(capped_by_expiry(five_days, now, None), five_days);
    }

    /// After a renewal the cap reads the certificate the renewal wrote, which is not always the
    /// one the client config points at.
    #[test]
    fn renewed_expiry_is_read_from_the_written_certificate() {
        let dir = tempfile::tempdir().unwrap();
        let cert_expiring_in = |name: &str, year: i32| {
            let mut params = rcgen::CertificateParams::default();
            params.not_after = rcgen::date_time_ymd(year, 1, 1);
            let key = rcgen::KeyPair::generate().unwrap();
            let cert = params.self_signed(&key).unwrap();
            let cert_path = dir.path().join(format!("{name}.pem"));
            let key_path = dir.path().join(format!("{name}.key"));
            std::fs::write(&cert_path, cert.pem()).unwrap();
            std::fs::write(&key_path, key.serialize_pem()).unwrap();
            ClientCert {
                cert_path: cert_path.display().to_string(),
                key_path: key_path.display().to_string(),
            }
        };
        let configured = cert_expiring_in("configured", 2030);
        let written = cert_expiring_in("written", 2031);
        let client_config = CarbideClientConfig::new(String::new(), Some(configured));

        assert_eq!(
            renewed_cert_expiry(&client_config, Some(&written)),
            Some(rcgen::date_time_ymd(2031, 1, 1).unix_timestamp())
        );
    }

    /// A call inside the renewal window skips: no renewal is attempted, so
    /// nothing counts and nothing logs.
    #[test]
    fn skipped_renewal_neither_counts_nor_logs() {
        let metrics = MetricsCapture::owned();
        // A fresh renewer's first renewal is days away, so this call skips.
        let mut renewer = ClientCertRenewer::new(
            "https://localhost:1".to_string(),
            Arc::new(CarbideClientConfig::new(String::new(), None)),
            metrics.instrumentation().clone(),
        );
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("current-thread runtime");
        let logs = capture_logs(|| {
            runtime.block_on(renewer.renew_certificates_if_necessary(None));
        });

        assert!(logs.is_empty(), "a skipped renewal must not log: {logs:?}");
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "ok")]),
            0.0
        );
        assert_eq!(
            metrics.counter_delta("carbide_certs_renewals_total", &[("outcome", "error")]),
            0.0
        );
    }
}
