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

// scout_stream.rs
// This module contains code related to managing scout agent connections.
// It includes the AgentConnection type, which holds the channels used for
// streaming communication, and the ConnectionRegistry, which contains a map
// of machine_id to AgentConnection along with an interface to send messages
// through it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use ::rpc::protos::forge::{ScoutStreamApiBoundMessage, ScoutStreamScoutBoundMessage};
use carbide_uuid::machine::MachineId;
use tokio::sync::{RwLock, mpsc, oneshot};
use tonic::Status;

use crate::CarbideError;

type ResponseFlows =
    Mutex<Option<HashMap<uuid::Uuid, oneshot::Sender<ScoutStreamApiBoundMessage>>>>;

/// Remove a waiting caller even if its RPC is canceled during enqueue or reply.
struct RegisteredFlow<'a> {
    flows: &'a ResponseFlows,
    id: uuid::Uuid,
}

impl Drop for RegisteredFlow<'_> {
    fn drop(&mut self) {
        if let Some(active) = self.flows.lock().unwrap().as_mut() {
            active.remove(&self.id);
        }
    }
}

// AgentConnection represents an active streaming connection to
// a scout agent. It contains the corresponding machine_id, the
// channels used to pass messages, and any additional metadata
// that we'd like.
struct AgentConnection {
    // machine_id is the identifier for this agent's machine.
    machine_id: MachineId,
    // connected_at is when this connection was established.
    connected_at: std::time::SystemTime,
    // flows are the active request/response flows currently
    // in flight over this connection.
    // tx is the sender for sending requests to the scout agent.
    tx: mpsc::Sender<Result<ScoutStreamScoutBoundMessage, Status>>,
    // rx is the receiver for getting responses from the scout agent.
    rx: Arc<RwLock<mpsc::Receiver<ScoutStreamApiBoundMessage>>>,
    // None means the incoming stream has closed and can no longer deliver replies.
    flows: Arc<ResponseFlows>,
    supports_register_evidence: bool,
}

// ConnectionRegistry is the interface for working with active
// scout agent connections. It maintains a map of machine ID
// to the AgentConnection, and exposes an interface to show
// current connections and send messages across them.
#[derive(Clone)]
pub(crate) struct ConnectionRegistry {
    // connections is used to map a machine_id to a scout
    // agent connection.
    connections: Arc<RwLock<HashMap<MachineId, AgentConnection>>>,
}

/// Whether failure happened before Scout could receive a command.
pub(crate) enum ScoutRequestError {
    /// The local channel never accepted the request; no Scout effect is possible.
    NotEnqueued(Status),
    /// The request may have reached Scout; a missing reply cannot prove completion.
    Uncertain(Status),
}

impl ConnectionRegistry {
    // new creates a new connection registry.
    pub(crate) fn new() -> Self {
        Self {
            connections: Arc::new(RwLock::new(HashMap::new())),
        }
    }

    // register adds a new scout agent connection to the registry,
    // provisioning data structures necessary for tracking the machine,
    // its singular connection, and active flows over the connection.
    pub(crate) async fn register(
        &self,
        machine_id: MachineId,
        tx: mpsc::Sender<Result<ScoutStreamScoutBoundMessage, Status>>,
        rx: mpsc::Receiver<ScoutStreamApiBoundMessage>,
        supports_register_evidence: bool,
    ) {
        let connection = AgentConnection {
            machine_id,
            connected_at: std::time::SystemTime::now(),
            tx,
            rx: Arc::new(RwLock::new(rx)),
            flows: Arc::new(Mutex::new(Some(HashMap::new()))),
            supports_register_evidence,
        };

        // And now background a connection-specific receiver whose job it
        // is to receive messages over the singular connection channel
        // and map the embedded message flow_uuid to an underlying oneshot
        // flow channel.
        let connection_flows = Arc::clone(&connection.flows);
        let connection_rx = Arc::clone(&connection.rx);
        tokio::spawn(async move {
            loop {
                let response = {
                    let mut rx_guard = connection_rx.write().await;
                    rx_guard.recv().await
                };

                let Some(response) = response else {
                    tracing::info!(
                        %machine_id,
                        "Scout agent connection closed",
                    );
                    break;
                };

                // Extract and validate flow_uuid.
                let flow_uuid = match extract_flow_uuid(&response, machine_id) {
                    Ok(uuid) => uuid,
                    Err(_) => continue,
                };

                // Authenticated mutation replies may already have settled a
                // saved command after its caller stopped waiting. Other dropped
                // reply kinds still deserve a warning, without dumping payloads.
                let mutation_reply = matches!(response.payload.as_ref(), Some(
                    ::rpc::forge::scout_stream_api_bound_message::Payload::MlxDeviceProfileSyncResponse(_)
                    | ::rpc::forge::scout_stream_api_bound_message::Payload::MlxDeviceConfigSetResponse(_)
                    | ::rpc::forge::scout_stream_api_bound_message::Payload::MlxDeviceConfigSyncResponse(_)
                    | ::rpc::forge::scout_stream_api_bound_message::Payload::MlxDeviceLockdownResponse(_)
                ));
                let mut flows = connection_flows.lock().unwrap();
                let delivered = flows
                    .as_mut()
                    .and_then(|active| active.remove(&flow_uuid))
                    .is_some_and(|sender| sender.send(response).is_ok());
                if !delivered {
                    if mutation_reply {
                        tracing::debug!(%machine_id, %flow_uuid,
                            "No API caller is waiting for this MLX command response");
                    } else {
                        tracing::warn!(%machine_id, %flow_uuid,
                            "No API caller consumed this Scout response");
                    }
                }
            }
            // A closed Scout response stream cannot satisfy its remaining
            // waiters. Wake them with uncertainty; this is not non-enqueue proof.
            connection_flows.lock().unwrap().take();
        });

        let mut connections = self.connections.write().await;
        connections.insert(machine_id, connection);
        tracing::info!(
            %machine_id,
            "Scout agent connection registered",
        );
    }

    /// Inspect the exact caller registration while its Scout stream remains open.
    #[cfg(test)]
    pub(crate) async fn has_waiter(&self, machine_id: MachineId, id: uuid::Uuid) -> bool {
        let connections = self.connections.read().await;
        connections.get(&machine_id).is_some_and(|connection| {
            connection
                .flows
                .lock()
                .unwrap()
                .as_ref()
                .is_some_and(|flows| flows.contains_key(&id))
        })
    }

    // unregister removes a scout agent connection from the registry.
    pub(crate) async fn unregister(&self, machine_id: MachineId) -> bool {
        let mut connections = self.connections.write().await;
        if connections.remove(&machine_id).is_some() {
            tracing::info!(
                %machine_id,
                "Scout agent connection unregistered",
            );
            true
        } else {
            tracing::info!(
                %machine_id,
                "Scout agent connection was not registered",
            );
            false
        }
    }

    // send_request sends a request to a scout agent and waits for a response.
    pub(crate) async fn send_request(
        &self,
        machine_id: MachineId,
        request: ScoutStreamScoutBoundMessage,
    ) -> Result<ScoutStreamApiBoundMessage, Status> {
        self.send_request_with_delivery(machine_id, request, None)
            .await
            .map_err(|error| match error {
                ScoutRequestError::NotEnqueued(status) | ScoutRequestError::Uncertain(status) => {
                    status
                }
            })
    }

    /// Preserve local non-enqueue evidence separately from a lost response.
    /// Dropping this future provides no evidence of whether delivery happened.
    pub(crate) async fn send_request_with_delivery(
        &self,
        machine_id: MachineId,
        request: ScoutStreamScoutBoundMessage,
        timeout: Option<std::time::Duration>,
    ) -> Result<ScoutStreamApiBoundMessage, ScoutRequestError> {
        let mut sent = false;
        let send = self.send_and_wait(machine_id, request, &mut sent);
        let Some(timeout) = timeout else {
            return send.await;
        };
        tokio::time::timeout(timeout, send).await.map_err(|_| {
            let status = CarbideError::MlxCommandDeadlineExceeded {
                machine_id,
                operation: "MLX command reply",
            }
            .into();
            if sent {
                ScoutRequestError::Uncertain(status)
            } else {
                ScoutRequestError::NotEnqueued(status)
            }
        })?
    }

    async fn send_and_wait(
        &self,
        machine_id: MachineId,
        request: ScoutStreamScoutBoundMessage,
        sent: &mut bool,
    ) -> Result<ScoutStreamApiBoundMessage, ScoutRequestError> {
        let Some(flow_uuid_pb) = request.flow_uuid.as_ref() else {
            return Err(ScoutRequestError::NotEnqueued(
                CarbideError::Internal {
                    message: format!(
                        "flow_uuid empty for flow with {machine_id}, unable to build flow",
                    ),
                }
                .into(),
            ));
        };

        let flow_uuid: uuid::Uuid = match flow_uuid_pb.clone().try_into() {
            Ok(flow_uuid) => flow_uuid,
            Err(e) => {
                return Err(ScoutRequestError::NotEnqueued(CarbideError::Internal {
                    message: format!(
                        "failed to decode flow_uuid (machine_id={machine_id}): {flow_uuid_pb:?}: {e:?}",
                    ),
                }
                .into()));
            }
        };

        let (connection_tx, connection_flows) = {
            let connections = self.connections.read().await;
            let connection = connections.get(&machine_id).ok_or_else(|| {
                ScoutRequestError::NotEnqueued(
                    CarbideError::NotFoundError {
                        kind: "scout stream connection",
                        id: machine_id.to_string(),
                    }
                    .into(),
                )
            })?;
            if request.identify_register_device.is_some() && !connection.supports_register_evidence
            {
                return Err(ScoutRequestError::NotEnqueued(Status::failed_precondition(
                    "register-managed NICs require an authenticated scout that reports the affected card",
                )));
            }
            (connection.tx.clone(), Arc::clone(&connection.flows))
        };

        let (response_tx, response_rx) = oneshot::channel();
        {
            let mut flows = connection_flows.lock().unwrap();
            let active = flows.as_mut().ok_or_else(|| {
                ScoutRequestError::NotEnqueued(Status::unavailable(format!(
                    "scout response stream closed for {machine_id}"
                )))
            })?;
            active.insert(flow_uuid, response_tx);
        }
        let _flow = RegisteredFlow {
            flows: &connection_flows,
            id: flow_uuid,
        };
        // And now the request to the scout agent.
        tracing::info!(
            %machine_id,
            %flow_uuid,
            "Sending request to Scout agent",
        );

        connection_tx.send(Ok(request)).await.map_err(|_| {
            ScoutRequestError::NotEnqueued(
                CarbideError::internal(format!(
                    "scout command stream closed before enqueue for {machine_id}, flow {flow_uuid}"
                ))
                .into(),
            )
        })?;
        *sent = true;

        // And now we wait for a response from the agent.
        // Reserved MLX mutations bound this wait in their sender. Other stream
        // callers retain their long-lived wait until a reply or disconnect.
        response_rx.await.map_err(|e| {
            ScoutRequestError::Uncertain(CarbideError::Internal {
                message: format!(
                    "response channel error (machine_id={machine_id}, flow_uuid={flow_uuid}): {e}",
                ),
            }
            .into())
        })
    }

    // is_connected checks if a machine is currently connected.
    pub(crate) async fn is_connected(&self, machine_id: MachineId) -> bool {
        let connections = self.connections.read().await;
        connections.contains_key(&machine_id)
    }

    // list_connected returns a list of all connected machines with connection info.
    pub(crate) async fn list_connected(&self) -> Vec<(MachineId, std::time::SystemTime)> {
        let connections = self.connections.read().await;
        connections
            .iter()
            .map(|(machine_id, conn)| {
                tracing::debug!(
                    machine_id = %conn.machine_id,
                    "active scout stream connection",
                );
                (*machine_id, conn.connected_at)
            })
            .collect()
    }
}

// extract_flow_uuid is a little helper to extract and validate flow_uuid,
// logging warnings depending on things that happen.
fn extract_flow_uuid(
    response: &ScoutStreamApiBoundMessage,
    machine_id: MachineId,
) -> Result<uuid::Uuid, ()> {
    let flow_uuid_pb = response.flow_uuid.as_ref().ok_or_else(|| {
        tracing::warn!(
            %machine_id,
            ?response,
            "Dropping Scout flow response with empty flow UUID",
        );
    })?;

    flow_uuid_pb.clone().try_into().map_err(|e| {
        tracing::warn!(
            %machine_id,
            ?flow_uuid_pb,
            error = ?e,
            "Failed to decode Scout flow UUID",
        );
    })
}
