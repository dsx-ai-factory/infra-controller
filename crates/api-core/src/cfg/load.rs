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

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Arc;

use carbide_nvlink_manager::config::{
    DefaultNmxCCa, DefaultNmxCClientTls, DefaultNmxCTls, NvLinkConfig,
};
use eyre::WrapErr;
use figment::providers::{Env, Format, Serialized, Toml};
use figment::value::{Dict, Map, Value};
use figment::{Figment, Metadata, Profile, Provider};
use itertools::Itertools;
use serde::de::DeserializeOwned;

use super::file::{
    CarbideConfig, DpfDeploymentConfig, InitialObjectsConfig, SupernicFirmwareProfileDiagnostic,
    VpcPeeringPolicy,
};

#[derive(Clone, Debug, Eq, PartialEq)]
struct UnknownConfigurationField {
    path: String,
    source: String,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Deprecation {
    /// The value is dropped.
    Ignored,
    /// The value is copied to the replacement key and still applies.
    StillInUse,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct DeprecatedConfigurationField {
    path: &'static str,
    source: String,
    replacement: Option<&'static str>,
    deprecation: Deprecation,
}

/// Configuration diagnostics collected before the process logging subscriber
/// can be initialized.
///
/// Call [`Self::emit`] immediately after logging setup so startup warnings are
/// observable before the server continues.
#[derive(Debug)]
#[must_use = "configuration diagnostics must be emitted after logging is initialized"]
pub struct ConfigurationDiagnostics {
    deny_unknown_fields: bool,
    unknown_fields: Vec<UnknownConfigurationField>,
    deprecated_fields: Vec<DeprecatedConfigurationField>,
    invalid_host_vendor_labels: Vec<String>,
    supernic_firmware_profile_diagnostics: Vec<SupernicFirmwareProfileDiagnostic>,
}

impl ConfigurationDiagnostics {
    /// Emit the collected configuration policy and warning events.
    pub fn emit(self) {
        tracing::info!(
            deny_unknown_fields = self.deny_unknown_fields,
            unknown_field_policy = if self.deny_unknown_fields {
                "deny"
            } else {
                "warn"
            },
            "Using configuration unknown-field policy"
        );

        log_unknown_fields(&self.unknown_fields);

        for field in self.deprecated_fields {
            match field.deprecation {
                Deprecation::StillInUse => tracing::warn!(
                    config_key = field.path,
                    config_source = %field.source,
                    replacement = field.replacement,
                    "Using deprecated configuration key"
                ),
                Deprecation::Ignored => tracing::warn!(
                    config_key = field.path,
                    config_source = %field.source,
                    replacement = field.replacement,
                    "Ignoring deprecated configuration key"
                ),
            }
        }

        for label in self.invalid_host_vendor_labels {
            tracing::error!(%label, "Host firmware configuration has invalid vendor");
        }

        for diagnostic in self.supernic_firmware_profile_diagnostics {
            diagnostic.emit();
        }
    }
}

fn remove_value_at_path(value: &mut Value, path: &[String]) -> bool {
    let Some((head, tail)) = path.split_first() else {
        return false;
    };

    match value {
        Value::Dict(_, values) if tail.is_empty() => values.remove(head).is_some(),
        Value::Dict(_, values) => values
            .get_mut(head)
            .is_some_and(|value| remove_value_at_path(value, tail)),
        Value::Array(_, values) => head
            .parse::<usize>()
            .ok()
            .and_then(|index| values.get_mut(index))
            .is_some_and(|value| remove_value_at_path(value, tail)),
        _ => false,
    }
}

fn resolve_error_metadata(mut error: figment::Error, figment: &Figment) -> figment::Error {
    if error.metadata.is_none() {
        error.metadata = figment.find_metadata(&error.path.join(".")).cloned();
    }
    if error.profile.is_none() {
        error.profile = Some(figment.profile().clone());
    }
    error
}

#[allow(clippy::result_large_err)] // Figment controls the error representation.
fn extract_with_unknown_fields<T>(
    figment: &Figment,
) -> Result<(T, Vec<UnknownConfigurationField>), figment::Error>
where
    T: DeserializeOwned,
{
    let mut value = figment.extract::<Value>()?;
    let mut unknown_fields = BTreeMap::new();

    loop {
        match T::deserialize(&value) {
            Ok(config) => return Ok((config, unknown_fields.into_values().collect())),
            Err(error) => {
                let figment::error::Kind::UnknownField(field, _) = &error.kind else {
                    return Err(resolve_error_metadata(error, figment));
                };

                let mut path = error.path.clone();
                if path.last().map(String::as_str) != Some(field) {
                    path.push(field.clone());
                }
                let dotted_path = path.join(".");
                let source = figment
                    .find_metadata(&dotted_path)
                    .map(super::provenance::source_label)
                    .unwrap_or_else(|| "configuration".to_string());

                if !remove_value_at_path(&mut value, &path) {
                    return Err(resolve_error_metadata(error, figment));
                }

                unknown_fields.insert(
                    dotted_path.clone(),
                    UnknownConfigurationField {
                        path: dotted_path,
                        source,
                    },
                );
            }
        }
    }
}

fn reject_unknown_fields_if_requested(
    unknown_fields: &[UnknownConfigurationField],
    deny_unknown_fields: bool,
) -> eyre::Result<()> {
    if unknown_fields.is_empty() || !deny_unknown_fields {
        return Ok(());
    }

    let fields = unknown_fields.iter().format_with(", ", |field, f| {
        f(&format_args!("{} ({})", field.path, field.source))
    });
    Err(eyre::eyre!("unknown configuration fields: {fields}"))
}

fn log_unknown_fields(unknown_fields: &[UnknownConfigurationField]) {
    for field in unknown_fields {
        tracing::warn!(
            config_key = %field.path,
            config_source = %field.source,
            "Ignoring unknown configuration key"
        );
    }
}

fn apply_unknown_field_policy(
    unknown_fields: &[UnknownConfigurationField],
    deny_unknown_fields: bool,
) -> eyre::Result<()> {
    reject_unknown_fields_if_requested(unknown_fields, deny_unknown_fields)?;
    log_unknown_fields(unknown_fields);
    Ok(())
}

/// Parse the `InitialObjectsConfig` file referenced by
/// [`CarbideConfig::initial_objects_file`], warning about unknown fields.
pub fn parse_initial_objects_config(path: &Path) -> eyre::Result<InitialObjectsConfig> {
    parse_initial_objects_config_with_policy(path, false)
}

/// Parse an `InitialObjectsConfig` using the caller's unknown-field policy.
pub fn parse_initial_objects_config_with_policy(
    path: &Path,
    deny_unknown_fields: bool,
) -> eyre::Result<InitialObjectsConfig> {
    let figment = Figment::new().merge(Toml::file(path));
    let (config, unknown_fields) = extract_with_unknown_fields::<InitialObjectsConfig>(&figment)
        .wrap_err_with(|| format!("while parsing InitialObjectsConfig at {}", path.display()))?;
    apply_unknown_field_policy(&unknown_fields, deny_unknown_fields)
        .wrap_err_with(|| format!("while parsing InitialObjectsConfig at {}", path.display()))?;
    Ok(config)
}

/// Return a list of all configuration files that were merged to create the
/// effective configuration, for logging purposes. This is used in error messages
/// when there is a problem with the configuration, to help the operator
/// understand which files to look at to fix the problem.
pub(crate) fn all_configuration_files(carbide_config: &CarbideConfig) -> Vec<&Path> {
    carbide_config
        .config_ctx
        .as_ref()
        .into_iter()
        .flat_map(|figment| figment.metadata())
        .filter_map(|metadata| metadata.source.as_ref()?.file_path())
        .collect()
}

/// Rewrites deprecated keys within one configuration provider, before Figment
/// applies provider precedence.
///
/// Keeping this at the provider boundary makes global < site < environment win
/// regardless of whether a source uses the deprecated or the current key.
/// Within one source, the current key wins when both are present.
struct NormalizeLegacyKeys<P>(P);

const LEGACY_KEY_NORMALIZERS: &[fn(&mut Dict)] =
    &[normalize_legacy_dpu_policy, normalize_legacy_web_ui];

impl<P: Provider> Provider for NormalizeLegacyKeys<P> {
    fn metadata(&self) -> Metadata {
        self.0.metadata()
    }

    fn data(&self) -> Result<Map<Profile, Dict>, figment::Error> {
        let mut data = self.0.data()?;
        for profile in data.values_mut() {
            for normalize in LEGACY_KEY_NORMALIZERS {
                normalize(profile);
            }
        }
        Ok(data)
    }

    fn profile(&self) -> Option<Profile> {
        self.0.profile()
    }
}

/// Moves `site_explorer.dpu_mode` to `site_explorer.dpu_policy`.
fn normalize_legacy_dpu_policy(profile: &mut Dict) {
    let Some(Value::Dict(_, site_explorer)) = profile.get_mut("site_explorer") else {
        return;
    };

    let legacy = site_explorer.remove("dpu_mode");
    let canonical_is_set = site_explorer
        .get("dpu_policy")
        .is_some_and(|value| !matches!(value, Value::Empty(..)));
    if !canonical_is_set && let Some(value) = legacy {
        site_explorer.insert("dpu_policy".to_string(), value);
    }
}

/// Copies the top-level `web_ui_*` keys under `web_ui`. The old keys stay so
/// startup can warn about them.
fn normalize_legacy_web_ui(profile: &mut Dict) {
    for (legacy, canonical) in [
        ("web_ui_sidebar_tools", "sidebar_tools"),
        ("web_ui_logs_link_template", "logs_link_template"),
    ] {
        let Some(value) = profile.get(legacy).cloned() else {
            continue;
        };
        let web_ui = profile
            .entry("web_ui".to_string())
            .or_insert_with(|| Value::from(Dict::new()));
        if let Value::Dict(_, fields) = web_ui {
            fields.entry(canonical.to_string()).or_insert(value);
        }
    }
}

fn merged_carbide_config_figment(config_path: &Path, site_config_path: Option<&Path>) -> Figment {
    merge_carbide_config_providers(
        Toml::file(config_path),
        site_config_path.map(Toml::file),
        Env::prefixed("CARBIDE_API_"),
    )
}

fn merge_carbide_config_providers(
    global: impl Provider,
    site: Option<impl Provider>,
    environment: impl Provider,
) -> Figment {
    // Apply defaults only to BF3, below all operator-supplied configuration sources.
    let mut figment = Figment::from(Serialized::default(
        "dpf.deployments.bf3",
        DpfDeploymentConfig::default(),
    ))
    .merge(NormalizeLegacyKeys(global));
    if let Some(site) = site {
        figment = figment.merge(NormalizeLegacyKeys(site));
    }
    figment.merge(NormalizeLegacyKeys(environment))
}

/// Load, normalize, and validate the Carbide API configuration, emitting
/// diagnostics immediately.
///
/// Callers that initialize logging from the loaded configuration must use
/// [`parse_carbide_config_with_deferred_diagnostics`] instead.
pub fn parse_carbide_config(
    config_path: &Path,
    site_config_path: Option<&Path>,
) -> eyre::Result<Arc<CarbideConfig>> {
    let (config, diagnostics) =
        parse_carbide_config_with_deferred_diagnostics(config_path, site_config_path)?;
    diagnostics.emit();
    Ok(config)
}

/// Load, normalize, and validate the Carbide API configuration while deferring
/// observable diagnostics until the caller has initialized logging.
pub fn parse_carbide_config_with_deferred_diagnostics(
    config_path: &Path,
    site_config_path: Option<&Path>,
) -> eyre::Result<(Arc<CarbideConfig>, ConfigurationDiagnostics)> {
    let merged_config = merged_carbide_config_figment(config_path, site_config_path);
    let (mut config, unknown_fields) = extract_with_unknown_fields::<CarbideConfig>(&merged_config)
        .wrap_err("failed to load configuration files")?;
    reject_unknown_fields_if_requested(&unknown_fields, config.deny_unknown_fields)
        .wrap_err("failed to load configuration files")?;

    let deprecated_fields = [
        (
            "force_dpu_nic_mode",
            config.deprecated_force_dpu_nic_mode.is_some(),
            Some("site_explorer.dpu_policy"),
            Deprecation::Ignored,
        ),
        (
            "site_explorer.force_dpu_nic_mode",
            config.site_explorer.deprecated_force_dpu_nic_mode.is_some(),
            Some("site_explorer.dpu_policy"),
            Deprecation::Ignored,
        ),
        (
            "rack_management_enabled",
            config.deprecated_rack_management_enabled.is_some(),
            None,
            Deprecation::Ignored,
        ),
        (
            "site_explorer.explore_mode",
            config.site_explorer.deprecated_explore_mode.is_some(),
            None,
            Deprecation::Ignored,
        ),
        (
            "web_ui_sidebar_tools",
            config.deprecated_web_ui_sidebar_tools.is_some(),
            Some("web_ui.sidebar_tools"),
            Deprecation::StillInUse,
        ),
        (
            "web_ui_logs_link_template",
            config.deprecated_web_ui_logs_link_template.is_some(),
            Some("web_ui.logs_link_template"),
            Deprecation::StillInUse,
        ),
    ]
    .into_iter()
    .filter(|(_, is_set, _, _)| *is_set)
    .map(
        |(path, _, replacement, deprecation)| DeprecatedConfigurationField {
            path,
            source: merged_config
                .find_metadata(path)
                .map(super::provenance::source_label)
                .unwrap_or_else(|| "configuration".to_string()),
            replacement,
            deprecation,
        },
    )
    .collect();

    let diagnostics = ConfigurationDiagnostics {
        deny_unknown_fields: config.deny_unknown_fields,
        unknown_fields,
        deprecated_fields,
        invalid_host_vendor_labels: config
            .host_models
            .iter()
            .filter(|(_, host)| host.vendor == bmc_vendor::BMCVendor::Unknown)
            .map(|(label, _)| label.clone())
            .collect(),
        supernic_firmware_profile_diagnostics: config.supernic_firmware_profile_diagnostics(),
    };

    config.config_ctx = Some(merged_config);

    // If the carbide config does not say whether to allow dynamically changing the bmc_proxy or
    // not, the API handler for changing the bmc_proxy setting will reject changes to it for safety
    // reasons (it can be dangerous in production environments.) But if the config already sets
    // bmc_proxy, default to allow_changing_bmc_proxy=true, as we only should be setting bmc_proxy
    // in dev environments in the first place.
    if config.site_explorer.allow_changing_bmc_proxy.is_none()
        && (config.site_explorer.bmc_proxy.load().is_some()
            || config.site_explorer.override_target_port.is_some()
            || config.site_explorer.override_target_ip.is_some())
    {
        tracing::debug!(
            "Carbide config contains override for bmc_proxy, allowing dynamic bmc_proxy configuration"
        );
        config.site_explorer.allow_changing_bmc_proxy = Some(true);
    }

    if let Some(old_update_limit) = config.max_concurrent_machine_updates {
        if let Some(new_update_limit) = config
            .machine_updater
            .max_concurrent_machine_updates_absolute
        {
            // Both specified, use the smaller
            config
                .machine_updater
                .max_concurrent_machine_updates_absolute =
                Some(std::cmp::min(old_update_limit, new_update_limit));
        } else {
            config
                .machine_updater
                .max_concurrent_machine_updates_absolute = config.max_concurrent_machine_updates;
        }
    }

    // Validate that admin-UI tool entries have unique names.
    config.validate_web_ui_sidebar_tools()?;
    config.validate_service_vpc_slots()?;
    if let Some(fnn) = &config.fnn {
        fnn.validate_route_targets()?;
    }
    // Reject endpoints with embedded secrets before tracing the configuration.
    config.validate_resource_pool_backends()?;
    config.api_admission_control.validate()?;
    config.validate_admin_lock_admission_permits()?;
    config
        .driver_rules()
        .wrap_err("invalid bmc_driver_rules configuration")?;
    config.validate_admission_covers_cert_manager()?;
    config
        .firmware_global
        .downloads
        .validate()
        .wrap_err("invalid firmware_global.downloads configuration")?;
    carbide_firmware::FirmwareArtifactCache::validate_capacity(
        config.firmware_global.nic_firmware_cache_capacity_bytes,
        config.firmware_global.downloads.max_download_bytes,
    )
    .wrap_err("invalid firmware_global.nic_firmware_cache_capacity_bytes configuration")?;
    for (name, firmware) in &config.host_models {
        carbide_firmware::config::validate_preingest_minimums(name, &firmware.components)
            .wrap_err_with(|| format!("invalid host_models.{name} configuration"))?;
    }

    if let Some(config) = &config.dsx_exchange_event_bus {
        config.periodic_state_republish.validate()?;
    }

    config
        .nvlink_config
        .get_or_insert_with(NvLinkConfig::default)
        // Defaulting later fills the certificate, key, and authority together and only when no
        // nmx_c_tls_* key is set, so a pair complete here stays complete.
        .nmx_c_tls_config()
        .wrap_err("invalid nvlink_config")?;

    // Publish the configured tool list so the admin-UI sidebar and per-machine
    // "Logs" deep link can read it back via `crate::configured_tools`. The list
    // is owned here (not in `carbide-api-web`) because it is derived from the
    // parsed config, before the web layer exists.
    crate::init_tools(config.web_ui.sidebar_tools.clone());

    // Publish the site name the same way, for the admin-UI sidebar header.
    crate::init_site_name(config.sitename.clone());

    // Publish the logs link URL template for the "Logs" link on machine and
    // endpoint detail pages.
    crate::init_logs_link_template(config.web_ui.logs_link_template.clone());

    // Publish the deployment-wide host naming policy so the DB layer can read it
    // wherever an interface is [re]named (same way we do it w/ `init_tools` above).
    db::host_naming::configure(config.host_naming_strategy);

    // Publish the admin-lock admission permit count the same way; the DB
    // layer gates the admin-segment lock waiters on it.
    db::machine_interface::configure_admin_lock_admission(config.admin_lock_admission_permits);

    if let Some(manager_config) = &config.component_manager {
        component_manager::rms::validate_rms_backend_rack_profiles(
            manager_config,
            &config.rack_profiles,
        )
        .map_err(|error| eyre::eyre!(error).wrap_err("invalid configuration"))?;
    }

    config
        .domain_profiles
        .validate()
        .map_err(|error| eyre::eyre!(error).wrap_err("invalid configuration"))?;

    model::tenant::validate_trust_domain_allowlist_patterns(
        &config.machine_identity.trust_domain_allowlist,
    )
    .map_err(|error| eyre::eyre!(error).wrap_err("invalid configuration"))?;

    model::tenant::validate_token_endpoint_domain_allowlist_patterns(
        &config.machine_identity.token_endpoint_domain_allowlist,
    )
    .map_err(|error| eyre::eyre!(error).wrap_err("invalid configuration"))?;

    if config.machine_identity.enabled
        && config.machine_identity.current_encryption_key_id.is_none()
    {
        return Err(eyre::eyre!(
            "current_encryption_key_id must be set in [machine_identity] when machine identity is enabled"
        )
        .wrap_err("invalid configuration"));
    }

    tracing::trace!(config = ?config.redacted(), "Carbide config");
    Ok((Arc::new(config), diagnostics))
}

/// Fills in NMX-C TLS settings the configuration leaves unset and logs the outcome.
///
/// Like [`log_vpc_peering_policy_deprecations`], the caller runs this after logging setup so the
/// outcome reaches the production subscriber.
pub fn apply_nmx_c_tls_defaults(config: &mut CarbideConfig) {
    let initial_domain_name = config.initial_domain_name.clone();
    let nvlink_config = config
        .nvlink_config
        .get_or_insert_with(NvLinkConfig::default);
    let DefaultNmxCTls { client, ca } = nvlink_config.apply_default_nmx_c_tls(
        Path::new(NvLinkConfig::DEFAULT_NMX_C_CLIENT_TLS_DIR),
        Path::new(NvLinkConfig::DEFAULT_NMX_C_FALLBACK_CA_CERT),
        initial_domain_name.as_deref(),
    );
    match client {
        DefaultNmxCClientTls::Applied => tracing::info!(
            tls_dir = NvLinkConfig::DEFAULT_NMX_C_CLIENT_TLS_DIR,
            authority = ?nvlink_config.nmx_c_tls_authority,
            "Using default client certificate for NMX-C connections"
        ),
        DefaultNmxCClientTls::CertificateMissing => tracing::warn!(
            tls_dir = NvLinkConfig::DEFAULT_NMX_C_CLIENT_TLS_DIR,
            "NMX-C connections have no TLS settings configured and no client certificate was \
             found in tls_dir, so they will present no client certificate. Mount \
             the certificate there (Helm nvSwitchTls.nicoClient.mountPath) or set the \
             nvlink_config.nmx_c_tls_* keys"
        ),
        DefaultNmxCClientTls::NotNeeded => {}
    }
    match ca {
        DefaultNmxCCa::Applied => tracing::info!(
            ca_cert = ?nvlink_config.nmx_c_tls_ca_cert_path,
            "Using default CA bundle for NMX-C connections"
        ),
        DefaultNmxCCa::Missing => tracing::warn!(
            client_tls_dir = NvLinkConfig::DEFAULT_NMX_C_CLIENT_TLS_DIR,
            fallback_ca_cert = NvLinkConfig::DEFAULT_NMX_C_FALLBACK_CA_CERT,
            "NMX-C is reached over HTTPS but no CA bundle is configured and \
             neither default exists; no NMX-C server certificate can be verified. Set \
             nvlink_config.nmx_c_tls_ca_cert_path"
        ),
        DefaultNmxCCa::NotNeeded => {}
    }
}

/// Logs deprecations that must be visible through the production subscriber.
///
/// Configuration is parsed before `carbide-api` initializes tracing, so these
/// warnings are deliberately emitted by the caller after logging setup.
pub fn log_vpc_peering_policy_deprecations(config: &CarbideConfig) {
    for (path, policy) in [
        ("vpc_peering_policy", config.vpc_peering_policy),
        (
            "vpc_peering_policy_on_existing",
            config.vpc_peering_policy_on_existing,
        ),
    ] {
        if policy != Some(VpcPeeringPolicy::Mixed) {
            continue;
        }
        let source = config
            .config_ctx
            .as_ref()
            .and_then(|figment| figment.find_metadata(path))
            .map(super::provenance::source_label)
            .unwrap_or_else(|| "configuration".to_string());
        tracing::warn!(
            config_key = path,
            config_source = %source,
            replacement = "exclusive",
            "VPC peering policy `mixed` is deprecated; it is treated as `exclusive`"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use carbide_test_support::Outcome::{Fails, FailsWith, Yields};
    use carbide_test_support::scenarios;
    use model::expected_machine::HostDpuPolicy;
    use tracing_subscriber::prelude::*;

    use super::*;
    use crate::cfg::file::BmcBackend;
    use crate::logging::stream::{LogStream, LogStreamLayer};

    #[test]
    #[allow(clippy::result_large_err)] // Figment controls the error representation.
    fn bf3_boot_hold_inherits_deployment_defaults() {
        figment::Jail::expect_with(|jail| {
            let defaults = DpfDeploymentConfig::default();
            let gb200_defaults = defaults.bf3_gb200();
            let boot_hold = "[dpf.deployments.bf3]\nenable_delay_host_init = true";
            let site_bfb = "https://example.com/site.bfb";
            for (site, custom_bfb, enabled) in [
                ("", None, false),
                (boot_hold, None, true),
                (boot_hold, Some(site_bfb), true),
            ] {
                let mut base = include_str!("test_data/min_config.toml").to_string();
                if let Some(bfb) = custom_bfb {
                    base += &format!("\n[dpf.deployments.bf3]\nbfb_url = '{bfb}'\n");
                }
                jail.create_file("base.toml", &base)?;
                jail.create_file("site.toml", site)?;
                let config =
                    parse_carbide_config(Path::new("base.toml"), Some(Path::new("site.toml")))
                        .expect("a partial BF3 deployment must load");
                let deployments = &config.dpf.deployments;
                deployments.validate_provisioning_sources().unwrap();
                deployments.validate_unique_identifiers().unwrap();
                for (deployment, expected) in [
                    (&deployments.bf3, &defaults),
                    (&deployments.bf3.bf3_gb200(), &gb200_defaults),
                ] {
                    assert_eq!(deployment.enable_delay_host_init, enabled);
                    assert_eq!(
                        deployment.bfb_url.as_deref(),
                        custom_bfb.or(expected.bfb_url.as_deref())
                    );
                    assert_eq!(deployment.flavor_name, expected.flavor_name);
                    assert_eq!(deployment.deployment_name, expected.deployment_name);
                    assert_eq!(deployment.node_label_key, expected.node_label_key);
                }
            }
            Ok(())
        });
    }

    #[test]
    fn bf3_defaults_do_not_supply_bf4_identifiers() {
        for name in ["bf4_generic", "bf4_astra"] {
            let partial = format!("[dpf.deployments.{name}]\nenable_delay_host_init = true");
            let error = merge_carbide_config_providers(
                Toml::string(include_str!("test_data/min_config.toml")),
                Some(Toml::string(&partial)),
                Toml::string(""),
            )
            .extract::<CarbideConfig>()
            .expect_err("BF4 deployment identifiers are required");
            assert!(error.to_string().contains("missing field `flavor_name`"));
        }
    }

    #[test]
    fn web_ui_settings_use_the_right_source() {
        scenarios!(
            run = |(global, site, environment): (&str, &str, &str)| {
                let global = format!("{}\n{global}", include_str!("test_data/min_config.toml"));
                merge_carbide_config_providers(
                    Toml::string(&global),
                    Some(Toml::string(site)),
                    Toml::string(environment),
                )
                .extract::<CarbideConfig>()
                .map(|config| (config.web_ui.logs_link_template, config.web_ui.sidebar_tools.len()))
                .map_err(drop)
            };
            "site files override global files with either format" {
                (
                    "[web_ui]\nlogs_link_template = 'global'",
                    "web_ui_logs_link_template = 'site'\n[[web_ui.sidebar_tools]]\nname = 'grafana'\ndisplay_name = 'Grafana'\nurl = 'https://grafana.example.com'",
                    "",
                ) => Yields(("site".to_string(), 1)),
                ("web_ui_logs_link_template = 'global'", "[web_ui]\nlogs_link_template = 'site'", "")
                    => Yields(("site".to_string(), 0)),
            }
            "environment variables override site files" {
                ("", "[web_ui]\nlogs_link_template = 'site'", "web_ui_logs_link_template = 'env'")
                    => Yields(("env".to_string(), 0)),
            }
            "empty nested fields override old fields in the same file" {
                (
                    "web_ui_logs_link_template = 'old'\n[[web_ui_sidebar_tools]]\nname = 'grafana'\ndisplay_name = 'Grafana'\nurl = 'https://grafana.example.com'\n[web_ui]\nlogs_link_template = ''\nsidebar_tools = []",
                    "",
                    "",
                ) => Yields((String::new(), 0)),
            }
            "an invalid web_ui section still fails when old fields are present" {
                ("web_ui = 42\nweb_ui_logs_link_template = 'old'", "", "") => Fails,
            }
        );
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn legacy_web_ui_keys_are_applied_warned_and_omitted() {
        figment::Jail::expect_with(|jail| {
            let config_text = format!(
                "{}\ndeny_unknown_fields = true\nweb_ui_logs_link_template = 'logs'\n\
                 [[web_ui_sidebar_tools]]\nname = 'grafana'\ndisplay_name = 'Grafana'\nurl = 'https://grafana.example.com'\n",
                include_str!("test_data/min_config.toml"),
            );
            jail.create_file("config.toml", &config_text)?;

            let stream = LogStream::new(16, 64 * 1024);
            let mut logs = stream.subscribe();
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
            let config = tracing::subscriber::with_default(subscriber, || {
                parse_carbide_config(Path::new("config.toml"), None)
            })
            .expect("strict configuration with the deprecated keys must load");

            assert_eq!(config.web_ui.logs_link_template, "logs");
            assert_eq!(config.web_ui.sidebar_tools.len(), 1);
            let serialized =
                toml::to_string(config.as_ref()).expect("loaded configuration must serialize");
            assert!(!serialized.contains("web_ui_"));

            let warnings = std::iter::from_fn(|| logs.try_recv().ok())
                .filter(|line| line.message == "Using deprecated configuration key")
                .map(|line| {
                    (
                        line.fields.get("config_key").cloned(),
                        line.fields.get("replacement").cloned(),
                    )
                })
                .collect::<Vec<_>>();
            assert_eq!(
                warnings,
                [
                    ("web_ui_sidebar_tools", "web_ui.sidebar_tools"),
                    ("web_ui_logs_link_template", "web_ui.logs_link_template"),
                ]
                .map(|(key, replacement)| (Some(key.to_string()), Some(replacement.to_string())))
            );
            Ok(())
        })
    }

    #[derive(Clone, Copy)]
    struct PolicyLayers {
        global_setting: &'static str,
        site_setting: &'static str,
        environment_value: Option<&'static str>,
    }

    #[allow(clippy::result_large_err)] // Figment controls the error representation.
    fn load_layered_dpu_policy(
        layers: PolicyLayers,
    ) -> Result<Option<HostDpuPolicy>, figment::Error> {
        let global_config = format!(
            "{}\n[site_explorer]\n{}\n",
            include_str!("test_data/min_config.toml"),
            layers.global_setting,
        );
        let site_config = format!("[site_explorer]\n{}\n", layers.site_setting);
        // Parse the same structured value as Env without mutating process state.
        let environment = layers
            .environment_value
            .unwrap_or("{}")
            .parse::<Value>()
            .expect("environment values parse infallibly");
        Ok(merge_carbide_config_providers(
            Toml::string(&global_config),
            Some(Toml::string(&site_config)),
            ("site_explorer", environment),
        )
        .extract::<CarbideConfig>()?
        .site_explorer
        .dpu_policy)
    }

    #[test]
    fn site_explorer_dpu_policy_respects_provider_precedence_across_legacy_key() {
        scenarios!(
            run = load_layered_dpu_policy;
            "site config overrides global config regardless of key spelling" {
                PolicyLayers {
                    global_setting: "dpu_policy = \"nic\"",
                    site_setting: "dpu_mode = \"no_dpu\"",
                    environment_value: None,
                } => Yields(Some(HostDpuPolicy::Ignore)),
                PolicyLayers {
                    global_setting: "dpu_mode = \"no_dpu\"",
                    site_setting: "dpu_policy = \"manage\"",
                    environment_value: None,
                } => Yields(Some(HostDpuPolicy::Manage)),
            }

            "environment overrides site config regardless of key spelling" {
                PolicyLayers {
                    global_setting: "",
                    site_setting: "dpu_policy = \"nic\"",
                    environment_value: Some("{dpu_mode=no_dpu}"),
                } => Yields(Some(HostDpuPolicy::Ignore)),
                PolicyLayers {
                    global_setting: "",
                    site_setting: "dpu_mode = \"no_dpu\"",
                    environment_value: Some("{dpu_policy=manage}"),
                } => Yields(Some(HostDpuPolicy::Manage)),
            }

            "canonical key wins within one provider" {
                PolicyLayers {
                    global_setting: concat!(
                        "dpu_policy = \"nic\"\n",
                        "dpu_mode = \"no_dpu\"",
                    ),
                    site_setting: "",
                    environment_value: None,
                } => Yields(Some(HostDpuPolicy::Nic)),
            }
        );
    }

    #[test]
    #[allow(clippy::result_large_err)] // Figment controls the error representation.
    fn rack_profile_attributes_merge_per_key_with_provider_precedence() -> Result<(), figment::Error>
    {
        // Environment input overrides duplicate keys while retaining unrelated keys.
        let global_config = format!(
            r#"{}

[rack_profiles.NVL72]
product_family = "gb200"
attributes = {{ attribute1 = "global", additional_attribute2 = "global" }}

[rack_profiles.NVL72.rack_capabilities.compute]
count = 18

[rack_profiles.NVL72.rack_capabilities.switch]
count = 9

[rack_profiles.NVL72.rack_capabilities.power_shelf]
count = 8
"#,
            include_str!("test_data/min_config.toml"),
        );

        let site_config = r#"
[rack_profiles.NVL72]
attributes = { attribute1 = "site", additional_attribute3 = "site" }
"#;
        let environment =
            "{NVL72={attributes={attribute1=environment,additional_attribute4=environment}}}"
                .parse::<Value>()
                .expect("environment values parse infallibly");
        let config = merge_carbide_config_providers(
            Toml::string(&global_config),
            Some(Toml::string(site_config)),
            ("rack_profiles", environment),
        )
        .extract::<CarbideConfig>()?;

        let attributes = &config.rack_profiles.get("NVL72").unwrap().attributes;

        assert_eq!(
            attributes,
            &HashMap::from([
                ("attribute1".to_string(), "environment".to_string()),
                ("additional_attribute2".to_string(), "global".to_string()),
                ("additional_attribute3".to_string(), "site".to_string()),
                (
                    "additional_attribute4".to_string(),
                    "environment".to_string(),
                ),
            ])
        );
        Ok(())
    }

    /// Domain profiles load from the global config and a site override changes one
    /// member count without restating the rest of the profile.
    #[test]
    #[allow(clippy::result_large_err)] // Figment controls the error representation.
    fn domain_profiles_load_and_merge_site_overrides() -> Result<(), figment::Error> {
        let global_config = format!(
            r#"{}

[domain_profiles.NVL72]
topology = "gb200_nvl72r1_c2g4_topology"
product_family = "gb200"

[domain_profiles.NVL72.members.compute]
name = "GB200"
count = 18

[domain_profiles.NVL72.members.switch]
count = 9
"#,
            include_str!("test_data/min_config.toml"),
        );
        let site_config = r#"
[domain_profiles.NVL72.members.compute]
count = 16
"#;
        let config = merge_carbide_config_providers(
            Toml::string(&global_config),
            Some(Toml::string(site_config)),
            (
                "rack_profiles",
                "{}".parse::<Value>()
                    .expect("empty environment value parses"),
            ),
        )
        .extract::<CarbideConfig>()?;

        let profile = config.domain_profiles.get("NVL72").unwrap();
        assert_eq!(
            profile.topology,
            model::domain_profile::DomainTopology::Gb200Nvl72
        );
        assert_eq!(profile.members.compute.count, 16);
        assert_eq!(profile.members.compute.name.as_deref(), Some("GB200"));
        assert_eq!(profile.members.switch.count, 9);
        config.domain_profiles.validate().unwrap();
        Ok(())
    }

    /// Unknown Domain Profile fields follow the configured policy at every depth: the
    /// loader warns and drops them by default and rejects them when strict.
    #[test]
    #[allow(clippy::result_large_err)]
    fn domain_profile_unknown_fields_follow_the_configured_policy() {
        // Each argument adds one line to the table named by its position.
        fn profile(profile: &str, members: &str, switch: &str) -> String {
            format!(
                "[domain_profiles.NVL72]\ntopology = \"gb200_nvl72r1_c2g4_topology\"\n{profile}\n\
                 [domain_profiles.NVL72.members]\n{members}\n\
                 [domain_profiles.NVL72.members.compute]\ncount = 18\n\
                 [domain_profiles.NVL72.members.switch]\ncount = 9\n{switch}\n"
            )
        }
        let strict = |profile: String| format!("deny_unknown_fields = true\n{profile}");

        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!(
                            "{}\n{settings}\n",
                            include_str!("test_data/min_config.toml")
                        ),
                    )
                    .unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| {
                            let profile = config.domain_profiles.get("NVL72").unwrap();
                            (profile.members.compute.count, profile.members.switch.count)
                        })
                        .map_err(|error| format!("{error:#}"))
                };
                "domain profile unknown fields" {
                    // The loader warns about a typo and drops it; the rest loads.
                    &profile("", "", "") => Yields((18, 9)),
                    &profile("extra = 1", "", "") => Yields((18, 9)),
                    &profile("", "extra = 1", "") => Yields((18, 9)),
                    &profile("", "", "extra = 1") => Yields((18, 9)),
                    // Strict configuration names the full path, including the profile key.
                    &strict(profile("extra = 1", "", ""))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: domain_profiles.NVL72.extra (config.toml)".to_string(),
                        ),
                    &strict(profile("", "extra = 1", ""))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: domain_profiles.NVL72.members.extra (config.toml)".to_string(),
                        ),
                    &strict(profile("", "", "extra = 1"))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: domain_profiles.NVL72.members.switch.extra (config.toml)".to_string(),
                        ),
                }
            );
            Ok(())
        })
    }

    /// Unknown Rack Profile fields follow the configured policy at every depth: the
    /// loader warns and drops them by default and rejects them when strict.
    #[test]
    #[allow(clippy::result_large_err)]
    fn rack_profile_unknown_fields_follow_the_configured_policy() {
        // Each argument adds one line to the table named by its position.
        fn profile(profile: &str, capabilities: &str, compute: &str) -> String {
            format!(
                "[rack_profiles.NVL72]\nproduct_family = \"gb200\"\n{profile}\n\
                 [rack_profiles.NVL72.rack_capabilities]\n{capabilities}\n\
                 [rack_profiles.NVL72.rack_capabilities.compute]\ncount = 18\n{compute}\n\
                 [rack_profiles.NVL72.rack_capabilities.switch]\ncount = 9\n\
                 [rack_profiles.NVL72.rack_capabilities.power_shelf]\ncount = 8\n"
            )
        }
        let strict = |profile: String| format!("deny_unknown_fields = true\n{profile}");

        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!(
                            "{}\n{settings}\n",
                            include_str!("test_data/min_config.toml")
                        ),
                    )
                    .unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| {
                            config
                                .rack_profiles
                                .get("NVL72")
                                .unwrap()
                                .rack_capabilities
                                .compute
                                .count
                        })
                        .map_err(|error| format!("{error:#}"))
                };
                "rack profile unknown fields" {
                    // The loader warns about a typo and drops it; the rest loads.
                    &profile("", "", "") => Yields(18),
                    &profile("extra = 1", "", "") => Yields(18),
                    &profile("", "extra = 1", "") => Yields(18),
                    &profile("", "", "extra = 1") => Yields(18),
                    // Strict configuration names the full path, including the profile key.
                    &strict(profile("extra = 1", "", ""))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: rack_profiles.NVL72.extra (config.toml)".to_string(),
                        ),
                    &strict(profile("", "extra = 1", ""))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: rack_profiles.NVL72.rack_capabilities.extra (config.toml)".to_string(),
                        ),
                    &strict(profile("", "", "extra = 1"))
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: rack_profiles.NVL72.rack_capabilities.compute.extra (config.toml)".to_string(),
                        ),
                }
            );
            Ok(())
        })
    }

    /// Loads downloader limits through the startup configuration path, including
    /// omission defaults, and rejects invalid limits before activating Core.
    #[test]
    #[allow(clippy::result_large_err)]
    fn firmware_download_limits_are_loaded_and_validated() {
        use carbide_firmware::downloader::FirmwareDownloadConfig;

        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    // The minimal production configuration isolates this nested section.
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| config.firmware_global.downloads.clone())
                        .map_err(|error| format!("{error:#}"))
                };
                "firmware download startup configuration" {
                    // Existing installations need no new section to receive bounded defaults.
                    "" => Yields(FirmwareDownloadConfig::default()),
                    // The loader warns and removes a misspelled nested key by default.
                    "[firmware_global.downloads]\nmax_download_byte = 1"
                        => Yields(FirmwareDownloadConfig::default()),
                    // Strict configuration turns that same typo into a startup error.
                    "deny_unknown_fields = true\n[firmware_global.downloads]\nmax_download_byte = 1"
                        => FailsWith(
                            "failed to load configuration files: unknown configuration fields: firmware_global.downloads.max_download_byte (config.toml)".to_string(),
                        ),
                    // Distinct values prove every operator setting reaches the canonical owner.
                    r#"[firmware_global.downloads]
max_concurrent_downloads = 2
max_download_bytes = 1024
connect_timeout_seconds = 3
read_timeout_seconds = 4
request_timeout_seconds = 5"#
                        => Yields(FirmwareDownloadConfig {
                            max_concurrent_downloads: 2,
                            max_download_bytes: 1024,
                            connect_timeout_seconds: 3,
                            read_timeout_seconds: 4,
                            request_timeout_seconds: 5,
                        }),
                    // Deserialization alone accepts zero; startup must run semantic validation.
                    "[firmware_global.downloads]\nmax_concurrent_downloads = 0"
                        => FailsWith(
                            "invalid firmware_global.downloads configuration: max_concurrent_downloads must be between 1 and 16".to_string(),
                        ),
                }
            );
            Ok(())
        })
    }

    /// Verifies site NTP configuration accepts IPv6 and mixed-family lists.
    #[test]
    #[allow(clippy::result_large_err)]
    fn ntp_servers_configuration_accepts_ipv6_and_mixed() {
        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| config.ntp_servers.clone())
                        .map_err(|error| format!("{error:#}"))
                };
                "ntp_servers configuration" {
                    r#"ntp_servers = ["2001:db8::123"]"# => Yields(vec!["2001:db8::123".parse().unwrap()]),
                    r#"ntp_servers = ["192.0.2.1", "2001:db8::123"]"# => Yields(vec![
                        "192.0.2.1".parse().unwrap(),
                        "2001:db8::123".parse().unwrap(),
                    ]),
                }
            );
            Ok(())
        })
    }

    /// A present firmware settings table defaults omitted delivery controls.
    #[test]
    #[allow(clippy::result_large_err)]
    fn firmware_delivery_defaults_apply_to_present_global_section() {
        use carbide_firmware::downloader::FirmwareDownloadConfig;
        use carbide_libmlx_model::firmware::FirmwareDeliveryMode;

        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                &format!(
                    "{}\n[firmware_global]\nmax_uploads = 1\n",
                    include_str!("test_data/min_config.toml")
                ),
            )?;
            let config = parse_carbide_config(Path::new("config.toml"), None)
                .expect("existing firmware settings accept omitted delivery controls");
            assert_eq!(config.firmware_global.max_uploads, 1);
            assert!(!config.firmware_global.nic_firmware_updates_enabled);
            assert!(config.firmware_global.nic_firmware_platforms.is_empty());
            assert_eq!(
                config.firmware_global.downloads,
                FirmwareDownloadConfig::default()
            );
            assert_eq!(
                config.firmware_global.nic_firmware_cache_capacity_bytes,
                16 * 1024 * 1024 * 1024
            );
            assert_eq!(
                config.firmware_global.nic_firmware_delivery_mode,
                FirmwareDeliveryMode::SiteCache
            );
            Ok(())
        })
    }

    /// Core startup loads the qualification table and rejects invalid entries.
    #[test]
    #[allow(clippy::result_large_err)]
    fn nic_firmware_platforms_load_through_core_startup() {
        let entry = r#"[[firmware_global.nic_firmware_platforms]]
sys_vendor = "vendor"
product_name = "host"
part_number = "card"
psid = "first"
[firmware_global.nic_firmware_platforms.options]
verify_image = false
verify_version = true
[firmware_global.nic_firmware_platforms.options.activation.CardReset]
reset_level = 3
"#;
        figment::Jail::expect_with(|jail| {
            let load = |entries: &str| {
                jail.create_file(
                    "config.toml",
                    &format!(
                        "{}\n[firmware_global]\nnic_firmware_updates_enabled = true\n{entries}",
                        include_str!("test_data/min_config.toml")
                    ),
                )
                .unwrap();
                parse_carbide_config(Path::new("config.toml"), None)
            };
            let config = load(entry).expect("qualified site policy");
            let global = &config.firmware_global;
            assert!(global.nic_firmware_updates_enabled);
            assert_eq!(global.nic_firmware_platforms.len(), 1);
            assert_eq!(global.nic_firmware_platforms[0].psid, "first");

            for (entries, error) in [
                // Duplicate identities would make execution depend on list order.
                (entry.repeat(2), "duplicate NIC firmware platform identity"),
                // The startup check uses the same timing limits as a saved operation.
                (
                    format!("{entry}post_reset_verify_timeout_seconds = 0"),
                    "1..=1800",
                ),
            ] {
                let diagnostic = format!("{:#}", load(&entries).expect_err("invalid site policy"));
                assert!(diagnostic.contains(error), "{diagnostic}");
            }
            Ok(())
        })
    }

    /// Loads BMC driver rule overrides and rejects any the drivers cannot
    /// serve before activating Core.
    #[test]
    #[allow(clippy::result_large_err)]
    fn bmc_driver_rules_are_loaded_and_validated() {
        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| {
                            config
                                .bmc_driver_rules
                                .iter()
                                .map(|rule| rule.id.clone())
                                .collect::<Vec<_>>()
                        })
                        .map_err(|error| format!("{error:#}"))
                };
                "BMC driver rule overrides" {
                    "" => Yields(Vec::new()),
                    r#"[[bmc_driver_rules]]
id = "site-xcc3"
matchers = [{ field = "manager_model", pattern = { kind = "exact", value = "XCC3" } }]
selections = { boot_order = "lenovo-xcc3-boot-order" }"#
                        => Yields(vec!["site-xcc3".to_string()]),
                    r#"[[bmc_driver_rules]]
id = "site-one-bmc"
matchers = [{ field = "manager_mac_address", pattern = { kind = "mac_address", value = "c4-5a-b1-c8-38-0d" } }]
selections = { power = "standard" }"#
                        => Yields(vec!["site-one-bmc".to_string()]),
                    r#"[[bmc_driver_rules]]
id = "site-one-bmc"
matchers = [{ field = "manager_mac_address", pattern = { kind = "mac_address", value = "not-a-mac" } }]
selections = { power = "standard" }"#
                        => FailsWith(
                            "failed to load configuration files: invalid MAC address not-a-mac: invalid length".to_string(),
                        ),
                    // A misspelled key inside a rule follows the same unknown-field policy.
                    "[[bmc_driver_rules]]\nid = \"site\"\nselections = { power = \"standard\" }\nquirk = []"
                        => Yields(vec!["site".to_string()]),
                    "deny_unknown_fields = true\n[[bmc_driver_rules]]\nid = \"site\"\nselections = { power = \"standard\" }\nquirk = []"
                        => FailsWith("failed to load configuration files: unknown configuration fields: bmc_driver_rules.0.quirk (configuration)".to_string()),
                    "[[bmc_driver_rules]]\nid = \"site\"\nselections = { power = \"no-such-driver\" }"
                        => FailsWith("invalid bmc_driver_rules configuration: unknown power driver no-such-driver".to_string()),
                    "[[bmc_driver_rules]]\nid = \"lenovo-xcc3\"\nselections = { power = \"standard\" }"
                        => FailsWith("invalid bmc_driver_rules configuration: rule id lenovo-xcc3 is used more than once".to_string()),
                }
            );
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn bluefield_patterns_require_one_operator_at_startup() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("base.toml", include_str!("test_data/min_config.toml"))?;
            let load = |patterns: &str, strict: bool| {
                let site = format!(
                    r#"
                    deny_unknown_fields = {strict}
                    [[site_explorer.host_bluefield_rules]]
                    id = "site-oem"
                    sources = ["system_pcie_device"]
                    product = "bluefield3_dpu"
                    part_numbers = [{patterns}]
                    "#
                );
                jail.create_file("site.toml", &site).unwrap();
                parse_carbide_config(Path::new("base.toml"), Some(Path::new("site.toml"))).map(
                    |config| {
                        !config
                            .site_explorer
                            .host_bluefield_rules
                            .uses_only_defaults()
                    },
                )
            };

            let alternatives =
                r#"{ exact = "OEM-A" }, { prefix = "OEM-B" }, { contains = "OEM-C" }"#;
            assert!(load(alternatives, true).unwrap());
            for strict in [false, true] {
                let ambiguous = r#"{ exact = "OEM-A", contains = "OEM-" }"#;
                let error =
                    load(ambiguous, strict).expect_err("ambiguous pattern must fail startup");
                let message = format!("{error:#}");
                assert!(message.contains("exactly one operator"), "{message}");
                assert!(
                    message.contains("\"exact\"") && message.contains("\"contains\""),
                    "{message}"
                );
            }
            Ok(())
        });
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn bluefield_bmc_rules_load_validate_and_reach_runtime_configs() {
        use model::DpuModel;
        use model::site_explorer::{ComputerSystem, EndpointExplorationReport};

        // Keep this self-contained example identical to the operator example.
        const SITE: &str = r#"
# Synthetic OEM inventory for illustration. Replace it with verified site values.
[[bluefield_bmc_rules]]
id = "site-oem-bf3-pilot-exception"
generation = "unknown"
conditions = [
  { sources = ["service_root_product", "chassis_model"], patterns = [{ exact = "OEM-BF3-PILOT" }] },
  { sources = ["system_part_number", "chassis_part_number"], patterns = [{ exact = "OEM-BF3-100-A" }] },
]

[[bluefield_bmc_rules]]
id = "site-oem-bf3-family"
generation = "bluefield3"
conditions = [
  { sources = ["service_root_product", "chassis_model"], patterns = [{ prefix = "OEM-BF3-" }] },
  { sources = ["system_part_number", "chassis_part_number"], patterns = [{ prefix = "OEM-BF3-100-" }] },
]
"#;
        figment::Jail::expect_with(|jail| {
            let global_rule = r#"[[bluefield_bmc_rules]]
id = "global-rule"
generation = "unknown"
conditions = [{sources=["system_part_number"], patterns=[{prefix="OEM-"}]}]
"#;
            jail.create_file(
                "base.toml",
                &format!(
                    "{}\n{}",
                    include_str!("test_data/min_config.toml"),
                    global_rule
                ),
            )?;
            let load = |site: &str, strict: bool| {
                jail.create_file(
                    "site.toml",
                    &format!("deny_unknown_fields = {strict}\n{site}"),
                )
                .unwrap();
                parse_carbide_config(Path::new("base.toml"), Some(Path::new("site.toml")))
            };
            let config = load(SITE, true).unwrap();
            let rules = &config.bluefield_bmc_rules;
            // Site arrays replace the global list, rather than appending to it.
            let saved = serde_json::to_value(rules).unwrap();
            assert_eq!(saved.as_array().unwrap().len(), 2);
            let roundtrip: model::site_explorer::BlueFieldBmcRules =
                serde_json::from_value(saved).unwrap();
            assert_eq!(*rules, roundtrip);
            assert_eq!(config.get_firmware_config().bluefield_bmc_rules(), rules);
            assert_eq!(
                &config
                    .machine_state_handler_site_config()
                    .bluefield_bmc_rules,
                rules
            );
            let preingestion = config.preingestion_manager();
            assert_eq!(preingestion.firmware.bluefield_bmc_rules(), rules);
            assert_eq!(
                preingestion
                    .firmware
                    .create_snapshot()
                    .bluefield_bmc_rules(),
                rules
            );
            for (product, part, expected) in [
                ("OEM-BF3-PILOT", "OEM-BF3-100-A", DpuModel::Unknown),
                ("OEM-BF3-PILOT", "OEM-BF3-100-B", DpuModel::BlueField3),
                ("OEM-BF3-PRODUCTION", "OEM-BF3-100-A", DpuModel::BlueField3),
                ("Other", "OEM-BF3-100-A", DpuModel::Unknown),
            ] {
                let report = EndpointExplorationReport {
                    service_root: Some(model::site_explorer::ServiceRoot {
                        product: Some(product.into()),
                        ..Default::default()
                    }),
                    systems: vec![ComputerSystem {
                        id: "Bluefield".into(),
                        part_number: Some(part.into()),
                        ..Default::default()
                    }],
                    ..Default::default()
                };
                assert_eq!(report.identify_dpu(rules), Some(expected));
            }
            for strict in [false, true] {
                for invalid in [
                    SITE.replace(
                        "generation = \"bluefield3\"",
                        "generation = \"unsupported\"",
                    ),
                    SITE.replace("{ prefix = \"OEM-BF3-\" }", "{ prefix = \" \" }"),
                    SITE.replace(
                        "{ exact = \"OEM-BF3-PILOT\" }",
                        "{ exact = \"OEM\", prefix = \"OEM\" }",
                    ),
                ] {
                    assert!(
                        load(&invalid, strict).is_err(),
                        "accepted malformed rules: {invalid}"
                    );
                }
            }
            assert!(
                load(
                    &SITE.replace("generation =", "unexpected_field = 1\ngeneration ="),
                    true
                )
                .is_err()
            );
            Ok(())
        });
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn host_serial_rules_load_from_site_config() {
        figment::Jail::expect_with(|jail| {
            jail.create_file("base.toml", include_str!("test_data/min_config.toml"))?;
            let load = |site: &str| {
                jail.create_file("site.toml", &format!("deny_unknown_fields = true\n{site}"))
                    .unwrap();
                parse_carbide_config(Path::new("base.toml"), Some(Path::new("site.toml")))
            };
            let rule = r#"[[site_explorer.host_serial_rules]]
id = "site-tray"
hardware_class = { prefix = "acme_" }
[site_explorer.host_serial_rules.source]
kind = "chassis_assembly"
chassis_id = { prefix = "Enclosure" }
name = { exact = "Tray FRU" }
"#;
            let config = load(rule).unwrap();
            assert!(
                config
                    .site_explorer
                    .host_serial_rules
                    .needs_chassis_assembly("ENCLOSURE-2")
            );
            // Exercise the production loader's strict field diagnostics and rule validation.
            for (site, error) in [
                (
                    rule.replace("chassis_assembly", "system_sku"),
                    "source.chassis_id",
                ),
                (rule.replace("Tray FRU", " "), "blank assembly selector"),
            ] {
                let result = load(&site).map(|_| ());
                let message = format!("{:#}", result.expect_err(&site));
                assert!(message.contains(error), "{site}: {message}");
            }
            Ok(())
        })
    }

    /// Configurations without the key use drivers, a site can still opt back
    /// into libredfish, and only the two clients parse.
    #[test]
    #[allow(clippy::result_large_err)]
    fn bmc_backend_defaults_to_drivers() {
        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| config.bmc_backend)
                        .map_err(|error| format!("{error:#}"))
                };
                "BMC backend" {
                    "" => Yields(BmcBackend::Drivers),
                    "bmc_backend = \"libredfish\"" => Yields(BmcBackend::Libredfish),
                    "bmc_backend = \"drivers\"" => Yields(BmcBackend::Drivers),
                    "bmc_backend = \"redfish\"" => FailsWith(
                        "failed to load configuration files: unknown variant: found `redfish`, expected ``libredfish` or `drivers`` for key \"default.bmc_backend\" in config.toml TOML file".to_string(),
                    ),
                }
            );
            Ok(())
        })
    }

    /// Validates the NIC cache budget through the production loader, including
    /// existing configurations that omit the new setting.
    #[test]
    #[allow(clippy::result_large_err)]
    fn nic_firmware_cache_capacity_is_loaded_and_validated() {
        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| config.firmware_global.nic_firmware_cache_capacity_bytes)
                        .map_err(|error| format!("{error:#}"))
                };
                "NIC cache startup budget" {
                    // Omission supports even the largest previously valid download limit.
                    "[firmware_global.downloads]\nmax_download_bytes = 17179869184"
                        => Yields(17179869184_u64),
                    // An explicit budget is preserved when it covers a maximum transfer.
                    "[firmware_global]\nnic_firmware_cache_capacity_bytes = 8\n[firmware_global.downloads]\nmax_download_bytes = 8"
                        => Yields(8_u64),
                    // The loader enforces the relation before Core performs startup writes.
                    "[firmware_global]\nnic_firmware_cache_capacity_bytes = 7\n[firmware_global.downloads]\nmax_download_bytes = 8"
                        => FailsWith("invalid firmware_global.nic_firmware_cache_capacity_bytes configuration: firmware cache capacity must cover max_download_bytes and be at most 1 TiB".to_string()),
                    // A budget above the supported storage bound is also rejected at loading.
                    "[firmware_global]\nnic_firmware_cache_capacity_bytes = 1099511627777"
                        => FailsWith("invalid firmware_global.nic_firmware_cache_capacity_bytes configuration: firmware cache capacity must cover max_download_bytes and be at most 1 TiB".to_string()),
                }
            );
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn nic_firmware_delivery_mode_is_loaded_and_validated() {
        use carbide_libmlx_model::firmware::FirmwareDeliveryMode;

        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |settings| {
                    jail.create_file(
                        "config.toml",
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    ).unwrap();
                    parse_carbide_config(Path::new("config.toml"), None)
                        .map(|config| config.firmware_global.nic_firmware_delivery_mode)
                        .map_err(drop)
                };
                "NIC firmware delivery policy" {
                    "" => Yields(FirmwareDeliveryMode::SiteCache),
                    "[firmware_global]\nnic_firmware_delivery_mode = \"direct\""
                        => Yields(FirmwareDeliveryMode::Direct),
                    "[firmware_global]\nnic_firmware_delivery_mode = \"automatic\""
                        => Fails,
                }
            );
            Ok(())
        })
    }

    /// Verifies production configuration loading traverses both admin and named
    /// profiles so invalid route targets cannot survive startup.
    #[test]
    #[allow(clippy::result_large_err)]
    fn route_targets_are_validated_during_startup_loading() {
        figment::Jail::expect_with(|jail| {
            // Put 257 valid targets in one prefix rule to exercise configured-pair admission.
            let oversized_targets = (0..=256).format_with(", ", |vni, f| {
                f(&format_args!("{{ asn = 64512, vni = {vni} }}"))
            });
            let oversized_conditional_exports = format!(
                "[fnn.routing_profiles.OVERSIZED]\nroute_targets_on_exports_by_prefix = [{{ prefix = \"0.0.0.0/0\", route_targets = [{oversized_targets}] }}]"
            );
            scenarios!(
                run = |(name, settings)| {
                    // Parse each invalid profile through the same deferred loader used at startup.
                    let path = format!("{name}.toml");
                    jail.create_file(
                        &path,
                        &format!("{}\n{settings}\n", include_str!("test_data/min_config.toml")),
                    )
                    .expect("write test configuration");
                    parse_carbide_config_with_deferred_diagnostics(Path::new(&path), None)
                        .map(drop)
                        .map_err(|error| format!("{error:#}"))
                };
                "route-target startup validation" {
                    // Admin profiles must not bypass semantic validation during startup.
                    (
                        "admin-profile",
                        r#"[fnn.admin_vpc]
enabled = true

[fnn.admin_vpc.routing_profile]
route_target_imports = [{ asn = 429000000, vni = 0, vni_self = true }]"#,
                    ) => FailsWith(
                        "fnn.admin_vpc.routing_profile.route_target_imports[0] is invalid: route target cannot specify both vni and vni_self".to_string(),
                    ),
                    // Every named profile entry must be visited, including export targets.
                    (
                        "named-profile",
                        r#"[fnn.routing_profiles.INVALID]
            route_targets_on_exports = [{ asn = 429000000, vni = 0, vni_self = true }]"#,
                    ) => FailsWith(
                        "fnn.routing_profiles.INVALID.route_targets_on_exports[0] is invalid: route target cannot specify both vni and vni_self".to_string(),
                    ),
                    // Admin conditional rules must reject ineffective target lists at startup.
                    (
                        "admin-conditional-exports",
                        r#"[fnn.admin_vpc]
enabled = true
[fnn.admin_vpc.routing_profile]
route_targets_on_exports_by_prefix = [{ prefix = "::/0", route_targets = [] }]"#,
                    ) => FailsWith(
                        "fnn.admin_vpc.routing_profile.route_targets_on_exports_by_prefix is invalid: route_targets must contain at least one route target".to_string(),
                    ),
                    // Named profiles must validate the match mode as well as nested targets.
                    (
                        "named-conditional-exports",
                        r#"[fnn.routing_profiles.INVALID]
            route_targets_on_exports_by_prefix = [{ prefix = "0.0.0.0/0", match_type = "exact", max_prefix_length = 0, route_targets = [{ asn = 64512, vni = 100 }] }]"#,
                    ) => FailsWith(
                        "fnn.routing_profiles.INVALID.route_targets_on_exports_by_prefix is invalid: max_prefix_length is only accepted with match_type = le".to_string(),
                    ),
                    // A valid prefix rule must not bypass semantic validation of its nested target.
                    (
                        "named-conditional-target",
                        r#"[fnn.routing_profiles.INVALID]
            route_targets_on_exports_by_prefix = [{ prefix = "0.0.0.0/0", match_type = "exact", route_targets = [{ asn = 429000000, vni = 0, vni_self = true }] }]"#,
                    ) => FailsWith(
                        "fnn.routing_profiles.INVALID.route_targets_on_exports_by_prefix[0].route_targets[0] is invalid: route target cannot specify both vni and vni_self".to_string(),
                    ),
                    // Startup must count targets within a rule rather than only prefix entries.
                    (
                        "named-conditional-pair-limit",
                        oversized_conditional_exports.as_str(),
                    ) => FailsWith(
                        "fnn.routing_profiles.OVERSIZED.route_targets_on_exports_by_prefix is invalid: route_targets_on_exports_by_prefix exceeds 256 prefix/route-target pairs".to_string(),
                    ),
                }
            );
            Ok(())
        })
    }

    /// Preserves omission versus explicit emptiness through real TOML loading,
    /// so an operator can disable null routes without activating the fallback.
    #[test]
    #[allow(clippy::result_large_err)]
    fn site_fabric_null_routes_distinguish_omitted_empty_and_configured() {
        figment::Jail::expect_with(|jail| {
            // Give the fallback and replacement disjoint coverage so they cannot be confused.
            let site_prefix: ipnetwork::IpNetwork = "10.0.0.0/8".parse().unwrap();
            let custom_route: ipnetwork::IpNetwork = "192.0.2.0/24".parse().unwrap();
            scenarios!(
                run = |(name, null_routes)| {
                    // Parse the file through the production loader, including defaults.
                    let path = format!("{name}.toml");
                    let config_text = format!(
                        "{}\nsite_fabric_prefixes = [\"10.0.0.0/8\"]\n{null_routes}\n",
                        include_str!("test_data/min_config.toml")
                    );
                    jail.create_file(&path, &config_text).expect("write test config");
                    parse_carbide_config(Path::new(&path), None)
                        .map(|config| {
                            // Check both stored presence and the resulting fallback decision.
                            (
                                config.site_fabric_null_routes.clone(),
                                config.effective_site_fabric_null_routes().to_vec(),
                            )
                        })
                        .map_err(|error| error.to_string())
                };
                "null-route configuration presence" {
                    // Omission inherits the configured site inventory.
                    ("omitted", "") => Yields((None, vec![site_prefix])),
                    // Explicit emptiness must suppress the nonempty fallback.
                    ("explicit-empty", "site_fabric_null_routes = []") => Yields((Some(vec![]), vec![])),
                    // A replacement must not be augmented with the inherited root.
                    ("configured", "site_fabric_null_routes = [\"192.0.2.0/24\"]") => Yields((Some(vec![custom_route]), vec![custom_route])),
                }
            );
            Ok(())
        })
    }

    /// Keeps legacy mixed policies loadable and their warnings available after
    /// tracing starts, so operators can identify both deprecated settings.
    #[test]
    #[allow(clippy::result_large_err)]
    fn mixed_vpc_peering_policies_warn_that_they_are_deprecated() {
        figment::Jail::expect_with(|jail| {
            // Both policy keys independently need an actionable deprecation warning.
            let config_text = format!(
                "{}\nvpc_peering_policy = \"mixed\"\nvpc_peering_policy_on_existing = \"mixed\"\n",
                include_str!("test_data/min_config.toml")
            );
            jail.create_file("config.toml", &config_text)?;

            // Match startup ordering: parse before installing the logging subscriber.
            let stream = LogStream::new(16, 64 * 1024);
            let mut logs = stream.subscribe();
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
            let config = parse_carbide_config(Path::new("config.toml"), None)
                .expect("deprecated mixed peering policies must remain parseable");
            tracing::subscriber::with_default(subscriber, || {
                log_vpc_peering_policy_deprecations(&config)
            });

            // Each warning must identify the key, source, and supported replacement.
            let mut warnings = std::iter::from_fn(|| logs.try_recv().ok())
                .filter(|line| {
                    line.message
                        == "VPC peering policy `mixed` is deprecated; it is treated as `exclusive`"
                })
                .collect::<Vec<_>>();
            warnings.sort_by_key(|line| line.fields.get("config_key").cloned());
            assert_eq!(warnings.len(), 2);
            assert_eq!(
                warnings
                    .iter()
                    .map(|line| line.fields.get("config_key").map(String::as_str))
                    .collect::<Vec<_>>(),
                vec![
                    Some("vpc_peering_policy"),
                    Some("vpc_peering_policy_on_existing"),
                ]
            );
            assert!(warnings.iter().all(|line| {
                line.level == "WARN"
                    && line.fields.get("config_source").map(String::as_str) == Some("config.toml")
                    && line.fields.get("replacement").map(String::as_str) == Some("exclusive")
            }));
            Ok(())
        })
    }

    /// Reports the NMX-C TLS default outcome through the subscriber installed after parsing,
    /// so it is not lost before logging setup. Assumes the default NMX-C client certificate
    /// mount does not exist on the test host.
    #[test]
    #[allow(clippy::result_large_err)]
    fn nmx_c_tls_default_outcome_is_logged_after_logging_setup() {
        figment::Jail::expect_with(|jail| {
            let config_text = format!(
                "{}\n[nvlink_config]\nenabled = true\n",
                include_str!("test_data/min_config.toml")
            );
            jail.create_file("config.toml", &config_text)?;

            // Match startup ordering: parse before installing the logging subscriber.
            let stream = LogStream::new(16, 64 * 1024);
            let mut logs = stream.subscribe();
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
            let mut config = Arc::unwrap_or_clone(
                parse_carbide_config(Path::new("config.toml"), None)
                    .expect("configuration with NVLink partitioning must load"),
            );
            tracing::subscriber::with_default(subscriber, || apply_nmx_c_tls_defaults(&mut config));

            let warning = std::iter::from_fn(|| logs.try_recv().ok())
                .find(|line| {
                    line.message.starts_with(
                        "NMX-C connections have no TLS settings configured and no client certificate",
                    )
                })
                .expect("missing NMX-C client certificate warning");
            assert_eq!(warning.level, "WARN");
            assert_eq!(
                warning.fields.get("tls_dir").map(String::as_str),
                Some(NvLinkConfig::DEFAULT_NMX_C_CLIENT_TLS_DIR)
            );
            Ok(())
        })
    }

    /// A client certificate without its key stops configuration loading, even with NVLink
    /// partitioning disabled, and the error names the missing setting.
    #[test]
    #[allow(clippy::result_large_err)]
    fn nmx_c_client_certificate_without_key_fails_configuration_loading() {
        figment::Jail::expect_with(|jail| {
            let config_text = format!(
                "{}\n[nvlink_config]\nnmx_c_tls_client_cert_path = \"/etc/nico/nmxc/client.crt\"\n",
                include_str!("test_data/min_config.toml")
            );
            jail.create_file("config.toml", &config_text)?;

            let error = parse_carbide_config(Path::new("config.toml"), None)
                .expect_err("a client certificate without its key must be rejected");
            let message = format!("{error:#}");
            assert!(message.contains("invalid nvlink_config"), "{message}");
            assert!(
                message.contains(
                    "nmx_c_tls_client_cert_path is set without nmx_c_tls_client_key_path"
                ),
                "{message}"
            );
            Ok(())
        })
    }

    /// A `host_models` minimum that does not match the component's version format stops
    /// configuration loading; a matching minimum loads.
    #[test]
    #[allow(clippy::result_large_err)]
    fn host_models_preingest_minimum_must_match_version_format() {
        for (minimum, loads) in [("97.10.7E.00.03", true), ("97.10.7E.00.3", false)] {
            figment::Jail::expect_with(|jail| {
                let config_text = format!(
                    r#"{}
[host_models.sr680a]
vendor = "Lenovo"
model = "ThinkSystem SR680a V4"

[host_models.sr680a.components.gpu]
current_version_reported_as = "^ExpBoard_1$"
preingest_upgrade_when_below = "{minimum}"
version_format = "vbios"
"#,
                    include_str!("test_data/min_config.toml")
                );
                jail.create_file("config.toml", &config_text)?;

                let result = parse_carbide_config(Path::new("config.toml"), None);
                if loads {
                    let config = result.expect("a minimum that matches the format must load");
                    let gpu = &config.host_models["sr680a"].components
                        [&model::firmware::FirmwareComponentType::Gpu];
                    assert_eq!(gpu.preingest_upgrade_when_below.as_deref(), Some(minimum));
                } else {
                    let error = result.expect_err("a mismatched minimum must be rejected");
                    let message = format!("{error:#}");
                    assert!(
                        message.contains("invalid host_models.sr680a configuration")
                            && message.contains(
                                "preingest_upgrade_when_below does not match version_format"
                            ),
                        "{message}"
                    );
                }
                Ok(())
            });
        }
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn legacy_keys_without_a_replacement_are_accepted_warned_and_omitted() {
        figment::Jail::expect_with(|jail| {
            let config_text = format!(
                "{}\ndeny_unknown_fields = true\nrack_management_enabled = true\n\
                 [site_explorer]\nexplore_mode = \"libredfish\"\n",
                include_str!("test_data/min_config.toml")
            );
            jail.create_file("config.toml", &config_text)?;

            let stream = LogStream::new(16, 64 * 1024);
            let mut logs = stream.subscribe();
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
            let config = tracing::subscriber::with_default(subscriber, || {
                parse_carbide_config(Path::new("config.toml"), None)
            })
            .expect("strict configuration with the deprecated key must load");

            assert_eq!(config.deprecated_rack_management_enabled, Some(true));
            assert_eq!(
                config.site_explorer.deprecated_explore_mode.as_deref(),
                Some("libredfish")
            );
            let serialized =
                toml::to_string(config.as_ref()).expect("loaded configuration must serialize");
            assert!(!serialized.contains("rack_management_enabled"));
            assert!(!serialized.contains("explore_mode"));

            let warnings = std::iter::from_fn(|| logs.try_recv().ok())
                .filter(|line| line.message == "Ignoring deprecated configuration key")
                .collect::<Vec<_>>();
            assert_eq!(
                warnings
                    .iter()
                    .map(|line| line.fields.get("config_key").map(String::as_str))
                    .collect::<Vec<_>>(),
                vec![
                    Some("rack_management_enabled"),
                    Some("site_explorer.explore_mode"),
                ]
            );
            assert!(warnings.iter().all(|line| {
                line.level == "WARN"
                    && line.fields.get("config_source").map(String::as_str) == Some("config.toml")
                    && line.fields.get("replacement").is_none()
            }));
            Ok(())
        })
    }

    /// Proves diagnostics collected during pre-logging parsing remain available
    /// for the production subscriber installed immediately afterward.
    #[test]
    #[allow(clippy::result_large_err)]
    fn deferred_configuration_diagnostics_emit_after_logging_starts() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "config.toml",
                r#"
                database_url = "postgres://test"
                listen = "[::]:1081"
                asn = 1
                force_dpu_nic_mode = false

                [site_explorer]
                force_dpu_nic_mode = true

                [table]
                site_fabric_prefixes = ["10.0.0.0/8"]

                [host_models.invalid-vendor]
                vendor = "Acme"
                model = "test"
                components = {}

                [supernic_firmware_profiles.config-part-number.config-psid]
                part_number = "profile-part-number"
                psid = "profile-psid"
                version = "1.0"
                firmware_url = "https://example.com/fw.bin"
                "#,
            )?;

            let parse_stream = LogStream::new(16, 64 * 1024);
            let mut parse_logs = parse_stream.subscribe();
            let parse_subscriber =
                tracing_subscriber::registry().with(LogStreamLayer::new(parse_stream));
            let parsed = tracing::subscriber::with_default(parse_subscriber, || {
                parse_carbide_config_with_deferred_diagnostics(Path::new("config.toml"), None)
            });
            let parse_lines = std::iter::from_fn(|| parse_logs.try_recv().ok()).collect::<Vec<_>>();
            let deferred_messages = [
                "Using configuration unknown-field policy",
                "Ignoring unknown configuration key",
                "Ignoring deprecated configuration key",
                "Host firmware configuration has invalid vendor",
                "firmware profile part_number does not match config key",
                "firmware profile psid does not match config key",
            ];
            assert!(
                parse_lines
                    .iter()
                    .all(|line| { !deferred_messages.contains(&line.message.as_str()) })
            );

            let (config, diagnostics) = parsed.expect("warn-mode configuration must load");
            assert!(config.site_fabric_prefixes.is_empty());
            assert_eq!(config.deprecated_force_dpu_nic_mode, Some(false));
            assert_eq!(
                config.site_explorer.deprecated_force_dpu_nic_mode,
                Some(true)
            );

            // Match production ordering by emitting the retained diagnostics
            // only after the process subscriber is available.
            let stream = LogStream::new(16, 64 * 1024);
            let mut logs = stream.subscribe();
            let subscriber = tracing_subscriber::registry().with(LogStreamLayer::new(stream));
            tracing::subscriber::with_default(subscriber, || diagnostics.emit());

            let lines = std::iter::from_fn(|| logs.try_recv().ok()).collect::<Vec<_>>();
            let unknown_warnings = lines
                .iter()
                .filter(|line| line.message == "Ignoring unknown configuration key")
                .collect::<Vec<_>>();
            assert_eq!(unknown_warnings.len(), 1);
            assert_eq!(unknown_warnings[0].level, "WARN");
            assert_eq!(
                unknown_warnings[0]
                    .fields
                    .get("config_key")
                    .map(String::as_str),
                Some("table")
            );
            assert_eq!(
                unknown_warnings[0]
                    .fields
                    .get("config_source")
                    .map(String::as_str),
                Some("config.toml")
            );

            let mut deprecated_warnings = lines
                .iter()
                .filter(|line| line.message == "Ignoring deprecated configuration key")
                .collect::<Vec<_>>();
            deprecated_warnings
                .sort_by_key(|line| line.fields.get("config_key").map(String::as_str));
            assert_eq!(deprecated_warnings.len(), 2);
            assert_eq!(
                deprecated_warnings
                    .iter()
                    .map(|line| line.fields.get("config_key").map(String::as_str))
                    .collect::<Vec<_>>(),
                vec![
                    Some("force_dpu_nic_mode"),
                    Some("site_explorer.force_dpu_nic_mode"),
                ]
            );
            assert!(deprecated_warnings.iter().all(|line| {
                line.level == "WARN"
                    && line.fields.get("config_source").map(String::as_str) == Some("config.toml")
                    && line.fields.get("replacement").map(String::as_str)
                        == Some("site_explorer.dpu_policy")
            }));

            let invalid_vendor_errors = lines
                .iter()
                .filter(|line| line.message == "Host firmware configuration has invalid vendor")
                .collect::<Vec<_>>();
            assert_eq!(invalid_vendor_errors.len(), 1);
            assert_eq!(invalid_vendor_errors[0].level, "ERROR");
            assert_eq!(
                invalid_vendor_errors[0]
                    .fields
                    .get("label")
                    .map(String::as_str),
                Some("invalid-vendor")
            );

            let part_number_warnings = lines
                .iter()
                .filter(|line| {
                    line.message == "firmware profile part_number does not match config key"
                })
                .collect::<Vec<_>>();
            assert_eq!(part_number_warnings.len(), 1);
            assert_eq!(part_number_warnings[0].level, "WARN");
            assert_eq!(
                part_number_warnings[0]
                    .fields
                    .get("config_key_part_number")
                    .map(String::as_str),
                Some("config-part-number")
            );
            assert_eq!(
                part_number_warnings[0]
                    .fields
                    .get("profile_part_number")
                    .map(String::as_str),
                Some("profile-part-number")
            );
            assert_eq!(
                part_number_warnings[0]
                    .fields
                    .get("psid")
                    .map(String::as_str),
                Some("config-psid")
            );

            let psid_warnings = lines
                .iter()
                .filter(|line| line.message == "firmware profile psid does not match config key")
                .collect::<Vec<_>>();
            assert_eq!(psid_warnings.len(), 1);
            assert_eq!(psid_warnings[0].level, "WARN");
            assert_eq!(
                psid_warnings[0]
                    .fields
                    .get("part_number")
                    .map(String::as_str),
                Some("config-part-number")
            );
            assert_eq!(
                psid_warnings[0]
                    .fields
                    .get("config_key_psid")
                    .map(String::as_str),
                Some("config-psid")
            );
            assert_eq!(
                psid_warnings[0]
                    .fields
                    .get("profile_psid")
                    .map(String::as_str),
                Some("profile-psid")
            );
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn unknown_site_override_field_is_collected_with_source() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                database_url = "postgres://test"
                listen = "[::]:1081"
                asn = 1
                "#,
            )?;
            jail.create_file(
                "site.toml",
                "[site_explorer]\nunknown_site_override_field = true",
            )?;

            let figment =
                merged_carbide_config_figment(Path::new("base.toml"), Some(Path::new("site.toml")));
            let (config, unknown_fields) = extract_with_unknown_fields::<CarbideConfig>(&figment)?;

            assert!(!config.deny_unknown_fields);
            assert_eq!(
                unknown_fields,
                vec![UnknownConfigurationField {
                    path: "site_explorer.unknown_site_override_field".to_string(),
                    source: "site.toml".to_string(),
                }]
            );
            apply_unknown_field_policy(&unknown_fields, config.deny_unknown_fields)
                .expect("unknown fields warn by default");
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn strict_mode_rejects_all_unknown_fields() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                database_url = "postgres://test"
                listen = "[::]:1081"
                asn = 1
                deny_unknown_fields = true
                unknown_root_field = true
                [site_explorer]
                unknown_nested_field = true
                "#,
            )?;

            let figment = merged_carbide_config_figment(Path::new("base.toml"), None);
            let (config, unknown_fields) = extract_with_unknown_fields::<CarbideConfig>(&figment)?;
            let error = apply_unknown_field_policy(&unknown_fields, config.deny_unknown_fields)
                .expect_err("strict mode rejects unknown fields");
            let message = error.to_string();
            assert!(message.contains("unknown_root_field (base.toml)"));
            assert!(message.contains("site_explorer.unknown_nested_field (base.toml)"));
            Ok(())
        })
    }

    #[test]
    fn resource_pool_unknown_fields_preserve_paths_and_configured_selectors() {
        let config_dir = tempfile::tempdir().expect("create configuration directory");
        let base_path = config_dir.path().join("base.toml");
        let site_path = config_dir.path().join("site.toml");
        std::fs::write(&base_path, include_str!("test_data/min_config.toml"))
            .expect("write base configuration");
        std::fs::write(
            &site_path,
            r#"
            [pools.test]
            type = "integer"
            backend = "shared"
            remote_pool = "provider-vnis"
            ranges = [{ start = "1", end = "10", unknown_range_field = true }]
            unknown_pool_field = true

            [resource_pool_backends.shared]
            type = "grpc"
            endpoint = "https://allocator.example"

            [resource_pool_backends.shared.tls]
            ca_cert_file = "absent-ca.pem"
            unknown_tls_field = true
            "#,
        )
        .expect("write site configuration");

        let figment = Figment::from(Toml::file(&base_path)).merge(Toml::file(&site_path));
        let (config, unknown_fields) = extract_with_unknown_fields::<CarbideConfig>(&figment)
            .expect("load configuration with unknown fields removed");
        let pool = &config.pools.as_ref().expect("configured pools")["test"];
        assert_eq!(pool.backend.as_deref(), Some("shared"));
        assert_eq!(pool.remote_pool.as_deref(), Some("provider-vnis"));
        config
            .validate_resource_pool_backends()
            .expect("validation does not read certificate files or activate gRPC");
        assert_eq!(
            unknown_fields,
            vec![
                UnknownConfigurationField {
                    path: "pools.test.ranges.0.unknown_range_field".to_string(),
                    // Figment's metadata lookup does not traverse array indexes.
                    source: "configuration".to_string(),
                },
                UnknownConfigurationField {
                    path: "pools.test.unknown_pool_field".to_string(),
                    source: "site.toml".to_string(),
                },
                UnknownConfigurationField {
                    path: "resource_pool_backends.shared.tls.unknown_tls_field".to_string(),
                    source: "site.toml".to_string(),
                },
            ]
        );
        apply_unknown_field_policy(&unknown_fields, false)
            .expect("warning policy accepts unknown fields");
        let error = apply_unknown_field_policy(&unknown_fields, true)
            .expect_err("strict policy rejects unknown fields");
        let message = error.to_string();
        assert!(message.contains("pools.test.ranges.0.unknown_range_field"));
        assert!(message.contains("pools.test.unknown_pool_field"));
        assert!(message.contains("resource_pool_backends.shared.tls.unknown_tls_field"));
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn invalid_unused_resource_pool_endpoints_do_not_expose_secrets() {
        const FAKE_SECRET: &str = "FAKE_RESOURCE_POOL_ENDPOINT_SECRET";
        figment::Jail::expect_with(|jail| {
            scenarios!(
                run = |(endpoint, expected_error): (&str, &str)| {
                    // No pool selects this definition; loading still validates it.
                    let config_text = format!(
                        "{}\n[resource_pool_backends.unused]\ntype = \"grpc\"\nendpoint = \"{endpoint}\"\n",
                        include_str!("test_data/min_config.toml")
                    );
                    jail.create_file("config.toml", &config_text).expect("write test configuration");

                    let stream = LogStream::new(16, usize::MAX);
                    let subscriber = tracing_subscriber::registry()
                        .with(tracing_subscriber::filter::LevelFilter::TRACE)
                        .with(LogStreamLayer::new(stream.clone()));
                    let result = tracing::subscriber::with_default(subscriber, || {
                        // The config dump records a Debug field at TRACE.
                        tracing::trace!(
                            capture = ?true,
                            "Capturing resource-pool configuration logs"
                        );
                        parse_carbide_config(Path::new("config.toml"), None)
                    });
                    let logs = stream.latest(usize::MAX);
                    assert!(logs.iter().any(|line| {
                        line.level == "TRACE"
                            && line.message == "Capturing resource-pool configuration logs"
                            && line.fields.iter().any(|(key, value)| {
                                key == "capture" && value == "true"
                            })
                    }));
                    assert!(logs.iter().all(|line| {
                        std::iter::once(&line.message)
                            .chain(line.fields.iter().map(|(_, value)| value))
                            .all(|value| !value.contains(FAKE_SECRET))
                    }));

                    result.map(drop).map_err(|error| {
                        let diagnostic = format!("{error:#}");
                        assert!(diagnostic.contains(expected_error), "{diagnostic}");
                        assert!(diagnostic.contains("unused"), "{diagnostic}");
                        assert!(!diagnostic.contains(FAKE_SECRET), "{diagnostic}");
                    })
                };
                "invalid unused endpoints keep secrets out of errors and logs" {
                    (
                        "https://user:FAKE_RESOURCE_POOL_ENDPOINT_SECRET@allocator.example:invalid-port",
                        "invalid endpoint URL: invalid port number",
                    ) => Fails,
                    (
                        "https://user:FAKE_RESOURCE_POOL_ENDPOINT_SECRET@allocator.example",
                        "endpoint must not contain credentials, a query, or a fragment",
                    ) => Fails,
                }
            );
            Ok(())
        })
    }

    #[test]
    #[allow(clippy::result_large_err)]
    fn invalid_known_field_still_fails_in_warning_mode() {
        figment::Jail::expect_with(|jail| {
            jail.create_file(
                "base.toml",
                r#"
                database_url = "postgres://test"
                listen = "[::]:1081"
                asn = 1
                max_database_connections = "many"
                "#,
            )?;

            let figment = merged_carbide_config_figment(Path::new("base.toml"), None);
            let error = extract_with_unknown_fields::<CarbideConfig>(&figment)
                .expect_err("invalid known values remain fatal");
            assert!(matches!(error.kind, figment::error::Kind::InvalidType(..)));
            assert_eq!(error.path, vec!["max_database_connections".to_string()]);
            Ok(())
        })
    }
}
