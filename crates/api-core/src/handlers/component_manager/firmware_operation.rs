// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

use db::compute_firmware_operation::FirmwareOperation;

use super::*;

/// Rack observations are persisted by the controller, independently of scope cleanup.
pub(super) fn statuses(operations: Vec<FirmwareOperation>) -> Vec<rpc::FirmwareUpdateStatus> {
    let mut statuses = Vec::with_capacity(operations.len());
    for operation in operations {
        let state = operation.state.0;
        let error = operation.error;
        let mut result = if let Some(error) = error {
            error_result(operation.machine_id.to_string(), error)
        } else {
            success_result(operation.machine_id.to_string())
        };
        result.firmware_operation_id = Some(operation.operation_id.to_string());
        statuses.push(rpc::FirmwareUpdateStatus {
            result: Some(result),
            state: map_fw_state(state),
            target_version: String::new(),
            updated_at: None,
        });
    }
    statuses
}

pub(super) fn database_status(error: db::DatabaseError) -> Status {
    match error {
        db::DatabaseError::InvalidArgument(message) => Status::invalid_argument(message),
        error => Status::internal(error.to_string()),
    }
}

/// Preserve the backend's rejection even if ownership compensation cannot be stored.
pub(super) async fn restore_after_rejection(
    api: &Api,
    operation_id: uuid::Uuid,
    machine_id: HostMachineId,
    lock: &db::work_lock_manager::WorkLock,
) {
    let result = async {
        let mut txn = api.txn_begin().await?;
        lock.fence_transaction(&mut txn).await?;
        db::compute_firmware_operation::restore(txn.as_mut(), operation_id, machine_id).await?;
        txn.commit().await?;
        Ok::<_, db::DatabaseError>(())
    }
    .await;
    if let Err(error) = result {
        tracing::warn!(%operation_id, %machine_id, %error, "failed to restore firmware status ownership after direct submission rejection");
    }
}
