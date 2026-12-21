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
use std::fmt::Display;

use axum::extract::{Path, State};
use axum::http::header::LOCATION;
use axum::http::{HeaderValue, StatusCode};
use axum::response::Response;
use axum::routing::get;
use axum::{Json, Router};
use serde_json::json;

use crate::bmc_state::BmcState;
use crate::json::JsonExt;
use crate::state::accounts::{Account, CreateAccountError};
use crate::{Callbacks, http, redfish};

pub(crate) fn resource() -> redfish::Resource<'static> {
    redfish::Resource {
        odata_id: Cow::Borrowed("/redfish/v1/AccountService"),
        odata_type: Cow::Borrowed("#AccountService.v1_9_0.AccountService"),
        id: Cow::Borrowed("AccountService"),
        name: Cow::Borrowed("Account Service"),
    }
}

pub(crate) fn add_routes<C: Callbacks>(r: Router<BmcState<C>>) -> Router<BmcState<C>> {
    r.route(&resource().odata_id, get(get_root).patch(patch_root))
        .route(
            &ACCOUNTS_COLLECTION_RESOURCE.odata_id,
            get(get_accounts::<C>).post(create_account::<C>),
        )
        .route(
            format!("{}/{{account_id}}", ACCOUNTS_COLLECTION_RESOURCE.odata_id).as_str(),
            get(get_account::<C>).patch(patch_account::<C>),
        )
}

const ACCOUNTS_COLLECTION_RESOURCE: redfish::Collection<'static> = redfish::Collection {
    odata_id: Cow::Borrowed("/redfish/v1/AccountService/Accounts"),
    odata_type: Cow::Borrowed("#ManagerAccountCollection.ManagerAccountCollection"),
    name: Cow::Borrowed("Accounts Collection"),
};
async fn get_root() -> Response {
    let service_attrs = json!({
        "AccountLockoutCounterResetAfter": 0,
        "AccountLockoutDuration": 0,
        "AccountLockoutThreshold": 0,
        "AuthFailureLoggingThreshold": 2,
        "LocalAccountAuth": "Fallback",
        "MaxPasswordLength": 40,
        "MinPasswordLength": 0,
    });
    service_attrs
        .patch(resource())
        .patch(ACCOUNTS_COLLECTION_RESOURCE.nav_property("Accounts"))
        .into_ok_response()
}

async fn patch_root() -> Response {
    http::ok_no_content()
}

fn account_resource(id: impl Display) -> redfish::Resource<'static> {
    redfish::Resource {
        odata_id: Cow::Owned(format!("{}/{id}", ACCOUNTS_COLLECTION_RESOURCE.odata_id)),
        odata_type: Cow::Borrowed("#ManagerAccount.v1_8_0.ManagerAccount"),
        name: Cow::Borrowed("User Account"),
        id: Cow::Owned(id.to_string()),
    }
}

fn account_json(account: &Account) -> serde_json::Value {
    json!({
        "UserName": account.username,
        "RoleId": account.role_id,
        "AccountTypes": ["Redfish"]
    })
    .patch(account_resource(&account.id))
}

async fn get_accounts<C: Callbacks>(State(state): State<BmcState<C>>) -> Response {
    let members = state
        .account_service_state
        .accounts()
        .iter()
        .map(|account| account_resource(&account.id).entity_ref())
        .collect::<Vec<_>>();
    ACCOUNTS_COLLECTION_RESOURCE
        .with_members(&members)
        .into_ok_response()
}

/// Creates the account the request describes and answers `201 Created` with
/// it, naming it in `Location`, as BMCs do.
async fn create_account<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Json(request): Json<serde_json::Value>,
) -> Response {
    let property = |name| {
        request
            .get(name)
            .and_then(serde_json::Value::as_str)
            .unwrap_or_default()
    };
    match state
        .account_service_state
        .create_account(
            property("UserName"),
            property("Password"),
            property("RoleId"),
        )
        .await
    {
        Ok(account) => {
            let location = account_resource(&account.id).odata_id;
            let mut response = account_json(&account).into_response(StatusCode::CREATED);
            response.headers_mut().insert(
                LOCATION,
                HeaderValue::from_str(&location).expect("account URIs are valid header values"),
            );
            response
        }
        Err(CreateAccountError::MissingProperty(property)) => {
            http::bad_request(&format!("{property} is required to create an account"))
        }
        Err(CreateAccountError::UserNameInUse) => {
            http::bad_request("an account with this UserName already exists")
        }
    }
}

async fn patch_account<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(account_id): Path<String>,
    Json(patch_account): Json<serde_json::Value>,
) -> Response {
    let Some(password) = patch_account
        .get("Password")
        .and_then(serde_json::Value::as_str)
    else {
        return json!("Password must be a string").into_response(StatusCode::BAD_REQUEST);
    };

    match state
        .account_service_state
        .update_password(&account_id, password)
        .await
    {
        Ok(true) => http::ok_no_content(),
        Ok(false) => http::not_found(),
        Err(error) => {
            tracing::error!(%error, %account_id, "failed to synchronize BMC account password");
            json!("Failed to synchronize BMC account password")
                .into_response(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn get_account<C: Callbacks>(
    State(state): State<BmcState<C>>,
    Path(account_id): Path<String>,
) -> Response {
    state
        .account_service_state
        .find(&account_id)
        .map(|account| account_json(&account).into_ok_response())
        .unwrap_or_else(http::not_found)
}
