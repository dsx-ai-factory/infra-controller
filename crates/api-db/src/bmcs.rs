// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Per-BMC state, keyed by MAC. NICo adds a pending action before it moves a
//! BMC onto the site-wide root password, so a stored credential never exists
//! without it, and removes it once the action is done or the BMC keeps its own
//! password. Preingestion and ingestion wait while a BMC has pending actions.

use std::collections::HashMap;

use mac_address::MacAddress;
use serde::{Deserialize, Serialize};
use sqlx::PgConnection;
use sqlx::types::Json;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

/// An action NICo still owes a BMC. Every action blocks preingestion and
/// ingestion until it is done, so routine work belongs elsewhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case")]
pub enum BmcAction {
    /// Apply the account policy, which needs an exploration report to select
    /// the platform driver.
    ApplyAccountPolicy,
}

/// Adds `action` to the BMC's pending actions unless it is already pending.
pub async fn add_pending_action(
    conn: &mut PgConnection,
    bmc_mac_address: MacAddress,
    action: BmcAction,
) -> DatabaseResult<()> {
    let query = "INSERT INTO bmcs (bmc_mac_address, pending_actions) \
                 VALUES ($1, jsonb_build_array($2::jsonb)) \
                 ON CONFLICT (bmc_mac_address) DO UPDATE SET \
                     pending_actions = CASE \
                         WHEN bmcs.pending_actions @> jsonb_build_array($2::jsonb) \
                         THEN bmcs.pending_actions \
                         ELSE bmcs.pending_actions || jsonb_build_array($2::jsonb) END";
    sqlx::query(query)
        .bind(bmc_mac_address)
        .bind(Json(action))
        .execute(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Removes `action` from the BMC's pending actions once it is done.
pub async fn complete_pending_action(
    conn: &mut PgConnection,
    bmc_mac_address: MacAddress,
    action: BmcAction,
) -> DatabaseResult<()> {
    let query = "UPDATE bmcs SET \
                     pending_actions = COALESCE( \
                         (SELECT jsonb_agg(pending) FROM jsonb_array_elements(pending_actions) pending \
                          WHERE pending <> $2::jsonb), \
                         '[]') \
                 WHERE bmc_mac_address = $1";
    sqlx::query(query)
        .bind(bmc_mac_address)
        .bind(Json(action))
        .execute(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// Records that NICo owes the BMC no actions.
pub async fn clear_pending_actions(
    conn: &mut PgConnection,
    bmc_mac_address: MacAddress,
) -> DatabaseResult<()> {
    let query = "UPDATE bmcs SET pending_actions = '[]' WHERE bmc_mac_address = $1";
    sqlx::query(query)
        .bind(bmc_mac_address)
        .execute(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(())
}

/// The pending actions, in order, of each BMC among `bmc_mac_addresses` that
/// has any. Every gate on pending actions uses this query.
pub async fn find_pending_actions(
    conn: impl DbReader<'_>,
    bmc_mac_addresses: &[MacAddress],
) -> DatabaseResult<HashMap<MacAddress, Vec<BmcAction>>> {
    if bmc_mac_addresses.is_empty() {
        return Ok(HashMap::new());
    }
    let query = "SELECT bmc_mac_address, pending_actions FROM bmcs \
                 WHERE bmc_mac_address = ANY($1) AND pending_actions <> '[]'";
    let rows: Vec<(MacAddress, Json<Vec<BmcAction>>)> = sqlx::query_as(query)
        .bind(bmc_mac_addresses)
        .fetch_all(conn)
        .await
        .map_err(|error| DatabaseError::query(query, error))?;
    Ok(rows
        .into_iter()
        .map(|(mac, Json(actions))| (mac, actions))
        .collect())
}

#[cfg(test)]
mod tests {
    use mac_address::MacAddress;
    use sqlx::PgPool;

    use super::{
        BmcAction, add_pending_action, clear_pending_actions, complete_pending_action,
        find_pending_actions,
    };

    #[crate::sqlx_test]
    async fn a_bmc_keeps_its_pending_actions_until_they_are_done(pool: PgPool) {
        let owed: MacAddress = "02:00:00:00:00:11".parse().unwrap();
        let other: MacAddress = "02:00:00:00:00:12".parse().unwrap();
        let macs = [owed, other];
        let pending = || find_pending_actions(&pool, &macs);
        let mut conn = pool.acquire().await.unwrap();

        // Adding an action twice keeps one copy.
        add_pending_action(&mut conn, owed, BmcAction::ApplyAccountPolicy)
            .await
            .unwrap();
        add_pending_action(&mut conn, owed, BmcAction::ApplyAccountPolicy)
            .await
            .unwrap();
        assert_eq!(
            pending().await.unwrap(),
            [(owed, vec![BmcAction::ApplyAccountPolicy])].into()
        );

        complete_pending_action(&mut conn, owed, BmcAction::ApplyAccountPolicy)
            .await
            .unwrap();
        assert!(pending().await.unwrap().is_empty());

        // A BMC that keeps its own password owes nothing.
        add_pending_action(&mut conn, owed, BmcAction::ApplyAccountPolicy)
            .await
            .unwrap();
        clear_pending_actions(&mut conn, owed).await.unwrap();
        clear_pending_actions(&mut conn, other).await.unwrap();
        assert!(pending().await.unwrap().is_empty());
    }
}
