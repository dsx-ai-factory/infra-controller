// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Switch credential resolution before ingestion.

use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialReader, Credentials,
};
use db::TransactionVending;
use mac_address::MacAddress;

use crate::error::ComponentManagerError;

#[derive(Clone, Copy, Debug)]
enum SwitchCredentialType {
    Bmc,
    Nvos,
}

/// Resolve NVOS credentials from Vault, then expected-switch inventory.
/// Credential-store errors do not fall back to inventory. Missing credentials
/// return [`ComponentManagerError::NotFound`]. This never writes credentials.
pub async fn resolve_nvos_credentials(
    pool: &sqlx::PgPool,
    credential_reader: &dyn CredentialReader,
    bmc_mac: MacAddress,
) -> Result<Credentials, ComponentManagerError> {
    resolve_credentials(pool, credential_reader, bmc_mac, SwitchCredentialType::Nvos).await
}

pub(crate) async fn resolve_bmc_credentials(
    pool: &sqlx::PgPool,
    credential_reader: &dyn CredentialReader,
    bmc_mac: MacAddress,
) -> Result<Credentials, ComponentManagerError> {
    resolve_credentials(pool, credential_reader, bmc_mac, SwitchCredentialType::Bmc).await
}

async fn resolve_credentials(
    pool: &sqlx::PgPool,
    credential_reader: &dyn CredentialReader,
    bmc_mac: MacAddress,
    credential_type: SwitchCredentialType,
) -> Result<Credentials, ComponentManagerError> {
    let key = match credential_type {
        SwitchCredentialType::Nvos => CredentialKey::SwitchNvosAdmin {
            bmc_mac_address: bmc_mac,
        },
        SwitchCredentialType::Bmc => CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot {
                bmc_mac_address: bmc_mac,
            },
        },
    };
    if let Some(credentials) = credential_reader
        .get_credentials(&key)
        .await
        .map_err(|error| {
            ComponentManagerError::Internal(format!(
                "failed to fetch credentials for {key:?}: {error}"
            ))
        })?
    {
        return Ok(credentials);
    }

    let map_error = |error: db::DatabaseError| {
        ComponentManagerError::Internal(format!(
            "failed to fetch expected credentials for {key:?}: {error}"
        ))
    };
    let mut txn = pool.txn_begin().await.map_err(map_error)?;
    let expected = db::expected_switch::find_by_bmc_mac_address(&mut txn, bmc_mac)
        .await
        .map_err(map_error)?;
    txn.commit().await.map_err(map_error)?;
    let credentials = expected
        .and_then(|expected| match credential_type {
            SwitchCredentialType::Bmc => Some(Credentials::new(
                expected.bmc_username,
                expected.bmc_password,
            )),
            SwitchCredentialType::Nvos => expected
                .nvos_username
                .zip(expected.nvos_password)
                .map(|(username, password)| Credentials::new(username, password)),
        })
        .ok_or_else(|| {
            ComponentManagerError::NotFound(format!("no credentials found for {key:?}"))
        })?;
    tracing::info!(
        ?credential_type,
        management_mac_address = %bmc_mac,
        "using expected inventory credentials because Vault credentials are absent"
    );
    Ok(credentials)
}
