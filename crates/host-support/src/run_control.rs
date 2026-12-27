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

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{OwnedRwLockReadGuard, OwnedRwLockWriteGuard, RwLock};
use tokio_util::sync::CancellationToken;

/// Cooperative shutdown and quiescence for a node service.
#[derive(Clone, Default)]
pub struct RunControl {
    cancellation: CancellationToken,
    active: Arc<RwLock<()>>,
}

impl RunControl {
    pub fn cancellation(&self) -> &CancellationToken {
        &self.cancellation
    }

    /// A worker holds the permit over one operation that can mutate node or Core state.
    pub async fn enter(&self) -> Option<OwnedRwLockReadGuard<()>> {
        self.cancellation
            .run_until_cancelled(self.active.clone().read_owned())
            .await
            .filter(|_| !self.cancellation.is_cancelled())
    }

    /// Queues behind any in-flight operations and prevents new ones while held.
    pub async fn pause(&self) -> Option<OwnedRwLockWriteGuard<()>> {
        self.cancellation
            .run_until_cancelled(self.active.clone().write_owned())
            .await
    }

    /// A child shares the pause gate and has an independently cancellable lifetime.
    pub fn child(&self) -> Self {
        Self {
            cancellation: self.cancellation.child_token(),
            active: self.active.clone(),
        }
    }

    pub async fn sleep(&self, duration: Duration) {
        self.cancellation
            .run_until_cancelled(tokio::time::sleep(duration))
            .await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn child_work_shares_pause_but_can_be_cancelled_independently() {
        let parent = RunControl::default();
        let child = parent.child();
        let active = child.enter().await.unwrap();

        let pause = parent.pause();
        tokio::pin!(pause);
        tokio::select! {
            biased;
            _ = &mut pause => panic!("pause granted before child finished active work"),
            () = std::future::ready(()) => {},
        }
        drop(active);
        let paused = pause.await.unwrap();
        child.cancellation().cancel();
        assert!(child.enter().await.is_none());
        drop(paused);
        assert!(parent.enter().await.is_some());
    }
}
