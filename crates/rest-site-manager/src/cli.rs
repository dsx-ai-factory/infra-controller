// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's command line.

use std::time::Duration;

use clap::Parser;

use crate::{authz, certmanager};

/// Default OTP lifetime in hours.
const DEFAULT_OTP_DURATION_HOURS: u32 = 24;

/// Largest `--otp-duration` accepted, ten years.
const MAX_OTP_DURATION_HOURS: u32 = 10 * 365 * 24;

/// Where a TLS certificate and its key are read from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TlsPaths {
    /// PEM certificate chain presented to clients.
    pub(crate) certificate: String,
    /// PEM private key for `certificate`.
    pub(crate) key: String,
}

/// Nico Site Manager Service.
#[derive(Debug, Parser)]
#[command(name = "nico-rest-site-manager", about = "Nico Site Manager Service")]
pub(crate) struct Cli {
    /// Print version number and exit
    #[arg(long)]
    pub(crate) version: bool,

    /// creds manager service endpoint used by backend
    #[arg(long, default_value = "https://localhost:8000")]
    creds_manager_url: String,

    /// CA that signed the creds manager endpoint's listener. That endpoint's
    /// host name must appear in its --dns-name SANs
    #[arg(long, default_value = "/etc/credsmgr-ca/ca.crt")]
    creds_manager_ca_path: String,

    /// Client certificate for creds manager; optional, requires matching
    /// key path
    #[arg(long, env = "CREDS_MANAGER_CLIENT_CERT_PATH", default_value = "")]
    creds_manager_client_cert_path: String,

    /// Client private key for creds manager; optional, requires matching
    /// certificate path
    #[arg(long, env = "CREDS_MANAGER_CLIENT_KEY_PATH", default_value = "")]
    creds_manager_client_key_path: String,

    /// How the Site routes authenticate their callers.
    #[command(flatten)]
    pub(crate) authorization: authz::Config,

    /// Log debug message to stderr
    ///
    /// Ignored. Set `RUST_LOG=debug` instead.
    #[arg(long)]
    debug: bool,

    /// TLS port to listen to
    #[arg(long, default_value_t = 8100)]
    pub(crate) listen_port: u16,

    /// Ingress host name for self signed certs
    #[arg(long, default_value = "sitemgr.forge.nvidia.com")]
    pub(crate) ingress_host: String,

    /// File path for server tls key
    #[arg(long, default_value = "")]
    tls_key_path: String,

    /// File path for server tls cert
    #[arg(long, default_value = "")]
    tls_cert_path: String,

    /// Namespace where service is deployed
    #[arg(long, env = "SITE_MANAGER_NS", default_value = "nico-rest")]
    pub(crate) namespace: String,

    /// OTP duration in hours
    #[arg(
        long,
        default_value_t = DEFAULT_OTP_DURATION_HOURS,
        value_parser = clap::value_parser!(u32).range(0..=i64::from(MAX_OTP_DURATION_HOURS)),
    )]
    otp_duration: u32,

    /// Deprecated and ignored
    #[arg(long, env = "SENTRY_DSN", default_value = "")]
    sentry_dsn: String,
}

impl Cli {
    /// Logs the flags that are accepted but not acted on as they were given.
    pub(crate) fn warn_about_overrides(&self) {
        if !self.sentry_dsn.is_empty() {
            tracing::warn!("--sentry-dsn / SENTRY_DSN is deprecated and ignored");
        }
        if self.debug {
            tracing::warn!("--debug is accepted and ignored; set RUST_LOG=debug instead");
        }
        if self.otp_duration != DEFAULT_OTP_DURATION_HOURS {
            tracing::warn!(
                otp_duration_hours = self.otp_duration,
                "OTP duration overridden"
            );
        }
    }

    /// How Cert Manager is reached and verified.
    pub(crate) fn cert_manager(&self) -> certmanager::Options {
        certmanager::Options {
            url: self.creds_manager_url.clone(),
            ca_path: self.creds_manager_ca_path.clone(),
            client_cert_path: self.creds_manager_client_cert_path.clone(),
            client_key_path: self.creds_manager_client_key_path.clone(),
        }
    }

    /// The TLS pair to serve with, or `None` to ask Cert Manager for one.
    pub(crate) fn tls_paths(&self) -> Option<TlsPaths> {
        (!self.tls_cert_path.is_empty() && !self.tls_key_path.is_empty()).then(|| TlsPaths {
            certificate: self.tls_cert_path.clone(),
            key: self.tls_key_path.clone(),
        })
    }

    /// How long a newly issued OTP stays valid.
    pub(crate) fn otp_validity(&self) -> Duration {
        Duration::from_secs(u64::from(self.otp_duration) * 3600)
    }
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;
    use clap::{CommandFactory, FromArgMatches};

    use super::*;

    /// Parses `args` as if they followed the binary name, ignoring any ambient
    /// environment variables bound to CLI flags.
    fn parse(args: &[&str]) -> Result<Cli, clap::Error> {
        let matches = Cli::command()
            .mut_args(|arg| arg.env(None))
            .try_get_matches_from(
                std::iter::once("nico-rest-site-manager").chain(args.iter().copied()),
            )?;
        Cli::from_arg_matches(&matches)
    }

    #[test]
    fn the_defaults_are_the_ones_a_bare_invocation_relied_on() {
        let cli = parse(&[]).expect("no flags is a valid invocation");

        assert_eq!(cli.listen_port, 8100);
        assert_eq!(cli.ingress_host, "sitemgr.forge.nvidia.com");
        assert_eq!(cli.namespace, "nico-rest");
        assert_eq!(cli.otp_validity(), Duration::from_secs(24 * 3600));
        assert_eq!(cli.tls_paths(), None);

        // Authorization is off unless a deployment asks for it, so a Site
        // Manager started by hand serves its routes as it always has.
        let authorization = &cli.authorization;
        assert_eq!(authorization.mode, authz::Mode::Disabled);
        assert!(authorization.allowed_identities.is_empty());
        assert!(authorization.client_ca_file.is_empty());
        assert_eq!(
            cli.cert_manager(),
            certmanager::Options {
                url: "https://localhost:8000".to_string(),
                ca_path: "/etc/credsmgr-ca/ca.crt".to_string(),
                client_cert_path: String::new(),
                client_key_path: String::new(),
            }
        );
    }

    #[test]
    fn the_flags_the_charts_pass_are_all_accepted() {
        let cli = parse(&[
            "--debug",
            "--listen-port=8100",
            "--namespace=nico-rest",
            "--creds-manager-url=https://nico-rest-cert-manager:8000",
            "--creds-manager-ca-path=/etc/credsmgr-ca/ca.crt",
            "--creds-manager-client-cert-path=/etc/credsmgr-client/tls.crt",
            "--creds-manager-client-key-path=/etc/credsmgr-client/tls.key",
            "--ingress-host=sitemgr.forge.nvidia.com",
            "--otp-duration=48",
            "--sentry-dsn=",
        ])
        .expect("the deployed flag set is valid");

        assert_eq!(cli.otp_validity(), Duration::from_secs(48 * 3600));
        assert_eq!(
            cli.cert_manager().client_cert_path,
            "/etc/credsmgr-client/tls.crt"
        );
    }

    #[test]
    fn the_authorization_flags_reach_the_authorizer() {
        let cli = parse(&[
            "--authorization-mode=ENFORCE",
            "--allowed-identities=spiffe://nico.local/nico-rest/sa/nico-rest-api,\
             spiffe://nico.local/nico-rest/sa/nico-rest-workflow",
            "--client-ca-file=/etc/tls/ca.crt",
        ])
        .expect("the authorization flags are valid");

        let authorization = &cli.authorization;
        assert_eq!(authorization.mode, authz::Mode::Enforce);
        assert_eq!(
            authorization.allowed_identities,
            [
                "spiffe://nico.local/nico-rest/sa/nico-rest-api",
                "spiffe://nico.local/nico-rest/sa/nico-rest-workflow",
            ]
        );
        assert_eq!(authorization.client_ca_file, "/etc/tls/ca.crt");
    }

    #[test]
    fn a_mode_that_is_not_one_of_the_three_is_refused() {
        // Read here rather than at startup, so a mode the chart misspells can
        // never reach an `Authorizer`.
        for mode in ["", "enforce", "Disabled", "off"] {
            let error = parse(&[&format!("--authorization-mode={mode}")])
                .expect_err("the mode is not one of the three");
            assert!(
                error.to_string().contains("authorization mode must be"),
                "{mode:?}: {error}"
            );
        }
    }

    #[test]
    fn a_tls_pair_is_taken_only_when_both_halves_are_given() {
        value_scenarios!(run = |(certificate, key): (&str, &str)| {
            parse(&[
                &format!("--tls-cert-path={certificate}"),
                &format!("--tls-key-path={key}"),
            ])
            .expect("paths are not validated at parse time")
            .tls_paths()
        };
            "a complete pair is served as given" {
                ("/tls/tls.crt", "/tls/tls.key") => Some(TlsPaths {
                    certificate: "/tls/tls.crt".to_string(),
                    key: "/tls/tls.key".to_string(),
                }),
            }

            "half a pair falls back to a self-issued certificate" {
                ("/tls/tls.crt", "") => None,
                ("", "/tls/tls.key") => None,
                ("", "") => None,
            }
        );
    }

    #[test]
    fn an_otp_duration_outside_the_representable_range_is_refused() {
        assert!(parse(&["--otp-duration=0"]).is_ok());
        assert!(parse(&[&format!("--otp-duration={MAX_OTP_DURATION_HOURS}")]).is_ok());
        assert!(parse(&[&format!("--otp-duration={}", MAX_OTP_DURATION_HOURS + 1)]).is_err());
        assert!(parse(&["--otp-duration=-1"]).is_err());
    }

    #[test]
    fn a_listen_port_outside_the_port_range_is_refused() {
        assert_eq!(parse(&["--listen-port=0"]).unwrap().listen_port, 0);
        assert!(parse(&["--listen-port=65536"]).is_err());
    }
}
