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

use std::sync::{Arc, Mutex};

use carbide_secrets::SecretsError;
use carbide_secrets::credentials::{
    BmcCredentialType, CredentialKey, CredentialReader, Credentials,
};
use futures_util::future::BoxFuture;
use mac_address::MacAddress;

type BmcRootRead = BoxFuture<'static, Result<Option<Credentials>, SecretsError>>;

/// Per-device lookups for inventory fixtures and tests controlling individual reads.
pub struct MockBmcRootReader {
    loader: Mutex<Arc<dyn Fn(MacAddress) -> BmcRootRead + Send + Sync>>,
}

impl MockBmcRootReader {
    pub fn new(loader: impl Fn(MacAddress) -> BmcRootRead + Send + Sync + 'static) -> Arc<Self> {
        Arc::new(Self {
            loader: Mutex::new(Arc::new(loader)),
        })
    }

    /// Inventory-only fixtures model BMCs with an already stored password.
    pub fn initialized() -> Arc<Self> {
        Self::new(|_| {
            Box::pin(async { Ok(Some(Credentials::new("root", "test-bmc-root-password"))) })
        })
    }

    pub fn set_loader(&self, loader: impl Fn(MacAddress) -> BmcRootRead + Send + Sync + 'static) {
        *self.loader.lock().unwrap() = Arc::new(loader);
    }
}

#[async_trait::async_trait]
impl CredentialReader for MockBmcRootReader {
    async fn get_credentials(
        &self,
        key: &CredentialKey,
    ) -> Result<Option<Credentials>, SecretsError> {
        let CredentialKey::BmcCredentials {
            credential_type: BmcCredentialType::BmcRoot { bmc_mac_address },
        } = key
        else {
            panic!("expected a per-BMC root credential lookup");
        };
        let loader = self.loader.lock().unwrap().clone();
        loader(*bmc_mac_address).await
    }
}

#[cfg(test)]
#[tokio::test]
async fn loader_can_replace_itself_before_returning_a_future() {
    let reader = MockBmcRootReader::initialized();
    let weak = Arc::downgrade(&reader);
    reader.set_loader(move |_| {
        let reader = weak.upgrade().unwrap();
        // Fail before set_loader would deadlock if the callback still held the mutex.
        assert!(reader.loader.try_lock().is_ok());
        reader.set_loader(|_| Box::pin(async { Ok(None) }));
        Box::pin(async { Ok(Some(Credentials::new("root", "first"))) })
    });

    let mac = "02:00:00:00:00:01".parse().unwrap();
    let key = crate::credentials::get_bmc_root_credential_key(mac);
    assert_eq!(
        reader.get_credentials(&key).await.unwrap(),
        Some(Credentials::new("root", "first"))
    );
    assert_eq!(reader.get_credentials(&key).await.unwrap(), None);
}
