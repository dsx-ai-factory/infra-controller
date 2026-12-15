// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Site Manager's route handlers, one module per resource.

pub(crate) mod otp;
pub(crate) mod site;
pub(crate) mod sitecreds;
pub(crate) mod system;

use axum::body::Bytes;
use kube::Api;
use kube::api::PostParams;
use kube::core::TypeMeta;
use serde::de::DeserializeOwned;

use crate::api::error::ApiError;
use crate::crds;
use crate::crds::Site;

/// The name of the Site resource holding the Site with this UUID.
pub(crate) fn site_resource_name(uuid: &str) -> String {
    format!("site-{uuid}")
}

/// Decodes a JSON request body
///
/// The REST API doesn't set Content-Type, so Axum's `Json` extractor would
/// reject these bodies with `415` before a handler ran.
pub(crate) fn decode_body<T: DeserializeOwned>(body: &Bytes) -> Result<T, serde_json::Error> {
    serde_json::from_slice(body)
}

/// Maps a Kubernetes failure onto the reply clients expect.
///
/// A missing Site is a `404`, anything else is a `500` carrying `message`.
pub(crate) fn site_error(error: &kube::Error, message: &'static str) -> ApiError {
    if is_not_found(error) {
        ApiError::not_found("Site not found")
    } else {
        ApiError::internal(message)
    }
}

/// Whether `error` is Kubernetes reporting that the object does not exist.
pub(crate) fn is_not_found(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.is_not_found())
}

/// Whether `error` is Kubernetes refusing a create because the name is taken.
pub(crate) fn is_already_exists(error: &kube::Error) -> bool {
    matches!(error, kube::Error::Api(status) if status.is_already_exists())
}

/// Writes `site.status` back through the status subresource.
pub(crate) async fn write_status(sites: &Api<Site>, site: &mut Site) -> Result<(), kube::Error> {
    let resource = crds::api_resource();
    site.types = Some(TypeMeta {
        api_version: resource.api_version.clone(),
        kind: resource.kind.clone(),
    });

    let name = site.metadata.name.clone().unwrap_or_default();
    sites
        .replace_status(&name, &PostParams::default(), &*site)
        .await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use carbide_test_support::value_scenarios;

    use super::*;
    use crate::types::SiteCreateRequest;

    #[test]
    fn a_site_resource_is_named_for_its_uuid() {
        value_scenarios!(run = |uuid: &str| site_resource_name(uuid);
            "the names the Go service wrote" {
                "11111111-2222-3333-4444-555555555555" =>
                    "site-11111111-2222-3333-4444-555555555555".to_string(),
                "" => "site-".to_string(),
            }
        );
    }

    #[test]
    fn a_body_without_a_content_type_still_decodes() {
        let request: SiteCreateRequest =
            decode_body(&Bytes::from_static(br#"{"siteuuid":"site-uuid"}"#)).unwrap();
        assert_eq!(request.site_uuid, "site-uuid");
    }

    #[test]
    fn an_empty_body_is_a_decode_failure() {
        assert!(decode_body::<SiteCreateRequest>(&Bytes::new()).is_err());
    }

    #[test]
    fn kubernetes_statuses_are_classified_for_the_reply_they_become() {
        let not_found = kube::Error::Api(Box::new(
            kube::core::Status::failure("not found", "NotFound").with_code(404),
        ));
        let already_exists = kube::Error::Api(Box::new(
            kube::core::Status::failure("already exists", "AlreadyExists").with_code(409),
        ));

        assert!(is_not_found(&not_found));
        assert!(!is_already_exists(&not_found));
        assert!(is_already_exists(&already_exists));
        assert!(!is_not_found(&already_exists));

        assert_eq!(
            site_error(&not_found, "Failed to retrieve Site"),
            ApiError::not_found("Site not found")
        );
        assert_eq!(
            site_error(&already_exists, "Failed to retrieve Site"),
            ApiError::internal("Failed to retrieve Site")
        );
    }
}
