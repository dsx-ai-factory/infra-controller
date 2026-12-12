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

//! Drive contents and serialization of virtual-media operations.

use std::borrow::Cow;
use std::sync::{Arc, Mutex};

/// Identity and capabilities of one configured virtual-media drive.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DeviceConfig {
    /// Identifier of the drive within its system.
    pub id: Cow<'static, str>,
    /// Display name of the drive.
    pub name: Cow<'static, str>,
    /// Media types advertised for the drive.
    pub media_types: Vec<Cow<'static, str>>,
}

/// Contents of a virtual-media drive, independent of its Redfish JSON representation.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub enum VirtualMediaContents {
    /// Empty drive after ejecting its media.
    #[default]
    Empty,
    /// Inserted media and its write policy.
    Inserted {
        /// Local path or URI of the media image.
        image: String,
        /// Whether the backend must expose the media read-only.
        write_protected: bool,
    },
}

/// One serialized virtual-media operation awaiting backend application.
///
/// The operation retains its drive lock when transferred to a backend actor, even
/// if the requesting HTTP future is cancelled. Call [`Self::commit`] after applying
/// it successfully, before replying. Dropping it without committing preserves the
/// previous drive contents and releases the lock.
#[derive(Debug)]
pub struct VirtualMediaUpdate {
    /// ComputerSystem containing the drive.
    pub system_id: String,
    /// Configured virtual-media device identifier.
    pub device_id: String,
    /// Requested drive contents.
    pub contents: VirtualMediaContents,
    device: Arc<DeviceState>,
    _operation: tokio::sync::OwnedMutexGuard<()>,
}

impl VirtualMediaUpdate {
    /// Publishes successfully applied contents and releases the drive lock.
    pub fn commit(self) {
        *self.device.media.lock().expect("mutex poisoned") = self.contents;
    }

    /// Publishes the requested contents before the backend has applied them, as a BMC that
    /// attaches a remote image at once and reads it later. The drive lock stays held until
    /// [`Self::commit`] or [`Self::fail`].
    pub fn publish_pending(&self) {
        *self.device.media.lock().expect("mutex poisoned") = self.contents.clone();
    }

    /// Publishes an empty drive after contents published by [`Self::publish_pending`] could
    /// not be applied, and releases the drive lock.
    pub fn fail(self) {
        *self.device.media.lock().expect("mutex poisoned") = VirtualMediaContents::Empty;
    }
}

/// A library user's handle to one configured virtual-media drive.
///
/// Redfish `InsertMedia` and `EjectMedia` hold the drive's operation lock from the
/// request until the backend has applied or rejected the change. [`Self::lock`]
/// takes the same lock, so an embedding application can read the published
/// contents and act on the attached medium without an insert or eject changing it.
#[derive(Clone, Debug)]
pub struct VirtualMediaDrive {
    device: Arc<DeviceState>,
}

impl VirtualMediaDrive {
    /// The drive's configured identifier.
    pub fn device_id(&self) -> &str {
        &self.device.config.id
    }

    pub(crate) fn config(&self) -> &DeviceConfig {
        &self.device.config
    }

    pub(crate) fn contents(&self) -> VirtualMediaContents {
        self.device.contents()
    }

    pub(crate) async fn begin_update(
        &self,
        system_id: String,
        contents: VirtualMediaContents,
    ) -> VirtualMediaUpdate {
        let VirtualMediaGuard { device, _operation } = self.lock().await;
        VirtualMediaUpdate {
            system_id,
            device_id: self.device_id().to_owned(),
            contents,
            device,
            _operation,
        }
    }

    /// Waits until no insert or eject is in progress on this drive, then holds
    /// off new ones until the guard is dropped.
    pub async fn lock(&self) -> VirtualMediaGuard {
        VirtualMediaGuard {
            device: self.device.clone(),
            _operation: self.device.operation.clone().lock_owned().await,
        }
    }

    /// Like [`Self::lock`], but returns `None` at once while an insert or eject
    /// is in progress, which may be waiting for a long backend operation.
    pub fn try_lock(&self) -> Option<VirtualMediaGuard> {
        let operation = self.device.operation.clone().try_lock_owned().ok()?;
        Some(VirtualMediaGuard {
            device: self.device.clone(),
            _operation: operation,
        })
    }
}

/// Holds a drive's operation lock. The published contents cannot change while it lives.
#[derive(Debug)]
pub struct VirtualMediaGuard {
    device: Arc<DeviceState>,
    _operation: tokio::sync::OwnedMutexGuard<()>,
}

impl VirtualMediaGuard {
    /// The published contents of the drive.
    pub fn contents(&self) -> VirtualMediaContents {
        self.device.contents()
    }

    /// Publishes an empty drive after the backend ejected its medium.
    pub(crate) fn clear(&self) {
        *self.device.media.lock().expect("mutex poisoned") = VirtualMediaContents::Empty;
    }
}

#[derive(Debug)]
struct DeviceState {
    config: DeviceConfig,
    media: Mutex<VirtualMediaContents>,
    operation: Arc<tokio::sync::Mutex<()>>,
}

impl DeviceState {
    fn contents(&self) -> VirtualMediaContents {
        self.media.lock().expect("mutex poisoned").clone()
    }
}

pub(crate) struct VirtualMediaState {
    drives: Vec<VirtualMediaDrive>,
}

impl VirtualMediaState {
    pub(crate) fn new(devices: Vec<DeviceConfig>) -> Self {
        Self {
            drives: devices
                .into_iter()
                .map(|config| VirtualMediaDrive {
                    device: Arc::new(DeviceState {
                        config,
                        media: Mutex::new(VirtualMediaContents::Empty),
                        operation: Arc::new(tokio::sync::Mutex::new(())),
                    }),
                })
                .collect(),
        }
    }

    pub(crate) fn device_ids(&self) -> impl Iterator<Item = &str> {
        self.drives.iter().map(VirtualMediaDrive::device_id)
    }

    pub(crate) fn drive(&self, device_id: &str) -> Option<VirtualMediaDrive> {
        self.drives
            .iter()
            .find(|drive| drive.device_id() == device_id)
            .cloned()
    }
}
