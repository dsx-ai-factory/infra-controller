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

/// Post-flash discovery repeats registration without resetting mlxconfig parameters.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum DiscoveryKind {
    Initial,
    AfterFirmwareUpdate,
}

impl DiscoveryKind {
    pub(super) fn from_action(action: &Action) -> Option<Self> {
        match action {
            Action::Discovery(_) => Some(Self::Initial),
            Action::Rediscovery(_) => Some(Self::AfterFirmwareUpdate),
            _ => None,
        }
    }
}

/// In service mode Core can redeliver discovery after an aborted quote. Keep
/// preparation for that action across polls, including failed control queries.
#[derive(Default)]
pub(super) struct DiscoveryAction {
    retry_since: Option<tokio::time::Instant>,
    kind: Option<DiscoveryKind>,
}

impl DiscoveryAction {
    pub(super) fn awaiting_quote(&self) -> bool {
        self.retry_since.is_some()
    }

    pub(super) fn observe_offer(&mut self, action: Option<&Action>) {
        // `Retry` asks for another poll without replacing the prepared discovery.
        if let Some(action) = action
            && !matches!(action, Action::Retry(_))
        {
            let kind = DiscoveryKind::from_action(action);
            if kind.is_none() || kind != self.kind {
                self.retry_since = None;
            }
            self.kind = kind;
        }
    }

    /// An empty response or `Retry` gives no new instruction. Other changes of
    /// action end the previous Discovery, even if Core requests it again later.
    pub(super) fn action_to_handle(
        &mut self,
        action: Option<Action>,
        retry_delay: std::time::Duration,
    ) -> Option<Action> {
        let action = action?;
        self.observe_offer(Some(&action));
        if DiscoveryKind::from_action(&action).is_some() {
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
        action: Action,
        result: Result<(), CarbideClientError>,
        calls: &RefCell<Vec<&'static str>>,
    ) -> Result<(), CarbideClientError> {
        assert_eq!(
            state.action_to_handle(Some(action.clone()), Duration::ZERO),
            Some(action),
        );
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

    /// Both discovery actions retain completed preparation while a fresh quote is pending.
    #[tokio::test]
    async fn redelivered_discovery_resumes_prepared_registration() {
        for action in [
            // Initial ingestion keeps its existing measured-boot retry behavior.
            Action::discovery(),
            // Post-flash discovery must not clear its newly prepared TPM again on redelivery.
            Action::Rediscovery(rpc::forge_agent_control_response::Discovery::default()),
        ] {
            let mut state = DiscoveryAction::default();
            let calls = RefCell::default();
            dispatch_discovery(&mut state, action.clone(), Err(aborted_quote()), &calls)
                .await
                .unwrap_err();

            // Core can ask for another poll if its state changed during contact
            // recording. Neither poll observation nor dispatch may discard preparation.
            state.observe_offer(Some(&Action::retry()));
            assert!(
                state.awaiting_quote(),
                "a retry offer must preserve preparation"
            );
            assert!(
                state
                    .action_to_handle(Some(Action::retry()), Duration::ZERO)
                    .is_none()
            );
            assert!(
                state.awaiting_quote(),
                "retry dispatch must preserve preparation"
            );
            assert!(state.action_to_handle(None, Duration::ZERO).is_none());
            assert!(
                state
                    .action_to_handle(Some(action.clone()), Duration::from_secs(60))
                    .is_none(),
                "{} must respect the quote retry delay",
                action.as_str_name(),
            );
            dispatch_discovery(&mut state, action.clone(), Err(aborted_quote()), &calls)
                .await
                .unwrap_err();
            dispatch_discovery(&mut state, action.clone(), Ok(()), &calls)
                .await
                .unwrap();
            assert_eq!(
                *calls.borrow(),
                ["prepare", "register", "register", "register", "complete"],
                "{} must resume registration without repeating preparation",
                action.as_str_name(),
            );
            assert!(
                !state.awaiting_quote(),
                "{} completed",
                action.as_str_name()
            );
        }
    }

    /// An explicit withdrawal or change in discovery kind ends the prepared action.
    #[tokio::test]
    async fn a_new_discovery_after_controller_withdrawal_prepares_again() {
        for (first, withdrawn, next) in [
            // Preserve the existing behavior when Core withdraws ordinary discovery.
            (Action::discovery(), Action::noop(), Action::discovery()),
            // Replacing post-flash discovery with ordinary discovery must prepare its IB configuration.
            (
                Action::Rediscovery(rpc::forge_agent_control_response::Discovery::default()),
                Action::discovery(),
                Action::discovery(),
            ),
        ] {
            let mut state = DiscoveryAction::default();
            let calls = RefCell::default();
            dispatch_discovery(&mut state, first.clone(), Err(aborted_quote()), &calls)
                .await
                .unwrap_err();
            assert_eq!(
                state.action_to_handle(Some(withdrawn.clone()), Duration::ZERO),
                Some(withdrawn),
            );
            dispatch_discovery(&mut state, next, Ok(()), &calls)
                .await
                .unwrap();
            assert_eq!(
                *calls.borrow(),
                ["prepare", "register", "prepare", "register", "complete"],
                "{} preparation was withdrawn",
                first.as_str_name(),
            );
        }
    }
}
