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

use ::rpc::forge as rpc;
use ::rpc::forge_agent_control_response::Action;
use carbide_uuid::machine::MachineId;

use crate::CarbideClientError;
use crate::cfg::Options;
use crate::client::create_forge_client;

/// In service mode Core can redeliver Discovery after an aborted quote. Keep
/// preparation for that action across polls, including failed control queries.
#[derive(Default)]
pub(super) struct DiscoveryAction {
    retry_since: Option<tokio::time::Instant>,
}

impl DiscoveryAction {
    pub(super) fn awaiting_quote(&self) -> bool {
        self.retry_since.is_some()
    }

    pub(super) fn observe_offer(&mut self, action: Option<&Action>) {
        if action.is_some_and(|action| !matches!(action, Action::Discovery(_))) {
            self.retry_since = None;
        }
    }

    /// An empty response gives no new instruction. Any explicit change of
    /// action ends the previous Discovery, even if Core requests it again later.
    pub(super) fn action_to_handle(
        &mut self,
        action: Option<Action>,
        retry_delay: std::time::Duration,
    ) -> Option<Action> {
        let action = action?;
        self.observe_offer(Some(&action));
        if matches!(action, Action::Discovery(_)) {
            if self
                .retry_since
                .is_some_and(|since| since.elapsed() < retry_delay)
            {
                return None;
            }
        } else if matches!(action, Action::Retry(_)) {
            return None;
        }
        Some(action)
    }

    pub(super) async fn run<T>(
        &mut self,
        prepare: impl Future<Output = Result<(), CarbideClientError>>,
        register: impl Future<Output = Result<T, CarbideClientError>>,
        complete: impl Future<Output = Result<(), CarbideClientError>>,
    ) -> Result<(), CarbideClientError> {
        if !self.awaiting_quote() {
            prepare.await?;
        }
        if let Err(error) = register.await {
            if self.awaiting_quote() || matches!(error, CarbideClientError::AttestQuoteAborted(_)) {
                self.retry_since = Some(tokio::time::Instant::now());
            }
            return Err(error);
        }
        complete.await?;
        self.retry_since = None;
        Ok(())
    }
}

pub(super) async fn completed(
    config: &Options,
    machine_id: &MachineId,
) -> Result<(), CarbideClientError> {
    let mut client = create_forge_client(config).await?;
    let request = tonic::Request::new(rpc::MachineDiscoveryCompletedRequest {
        machine_id: Some(*machine_id),
    });
    client.discovery_completed(request).await?;
    Ok(())
}
pub(super) async fn rebooted(
    config: &Options,
    machine_id: &MachineId,
) -> Result<(), CarbideClientError> {
    let mut client = create_forge_client(config).await?;
    let request = tonic::Request::new(rpc::MachineRebootCompletedRequest {
        machine_id: Some(*machine_id),
    });
    client.reboot_completed(request).await?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use super::*;

    async fn dispatch_discovery(
        state: &mut DiscoveryAction,
        result: Result<(), CarbideClientError>,
        calls: &RefCell<Vec<&'static str>>,
    ) -> Result<(), CarbideClientError> {
        assert!(matches!(
            state.action_to_handle(Some(Action::discovery()), Duration::ZERO),
            Some(Action::Discovery(_))
        ));
        state
            .run(
                async {
                    calls.borrow_mut().push("prepare");
                    Ok(())
                },
                async {
                    calls.borrow_mut().push("register");
                    result
                },
                async {
                    calls.borrow_mut().push("complete");
                    Ok(())
                },
            )
            .await
    }

    fn aborted_quote() -> CarbideClientError {
        CarbideClientError::AttestQuoteAborted(tonic::Status::aborted("fresh quote required"))
    }

    #[tokio::test]
    async fn redelivered_discovery_resumes_prepared_registration() {
        let mut state = DiscoveryAction::default();
        let calls = RefCell::default();
        dispatch_discovery(&mut state, Err(aborted_quote()), &calls)
            .await
            .unwrap_err();
        assert!(state.action_to_handle(None, Duration::ZERO).is_none());
        assert!(
            state
                .action_to_handle(Some(Action::discovery()), Duration::from_secs(60))
                .is_none()
        );
        dispatch_discovery(&mut state, Err(aborted_quote()), &calls)
            .await
            .unwrap_err();
        dispatch_discovery(&mut state, Ok(()), &calls)
            .await
            .unwrap();
        assert_eq!(
            *calls.borrow(),
            ["prepare", "register", "register", "register", "complete"]
        );
        assert!(!state.awaiting_quote());
    }

    #[tokio::test]
    async fn a_new_discovery_after_controller_withdrawal_prepares_again() {
        let mut state = DiscoveryAction::default();
        let calls = RefCell::default();
        dispatch_discovery(&mut state, Err(aborted_quote()), &calls)
            .await
            .unwrap_err();
        assert!(matches!(
            state.action_to_handle(Some(Action::noop()), Duration::ZERO),
            Some(Action::Noop(_))
        ));
        dispatch_discovery(&mut state, Ok(()), &calls)
            .await
            .unwrap();
        assert_eq!(
            *calls.borrow(),
            ["prepare", "register", "prepare", "register", "complete"]
        );
    }
}
