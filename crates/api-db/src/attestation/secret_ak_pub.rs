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
use carbide_uuid::DbTable;
use model::attestation::SecretAkPub;
use sqlx::PgConnection;

use crate::db_read::DbReader;
use crate::{DatabaseError, DatabaseResult};

#[cfg(test)]
mod test_explicit_columns;

/// Stores a challenge secret and its attestation public key, returning the inserted row.
/// A duplicate secret returns a database error.
/// An insert trigger removes stored entries older than one hour.
pub async fn insert(
    txn: &mut PgConnection,
    secret: &Vec<u8>,
    ak_pub: &Vec<u8>,
) -> DatabaseResult<SecretAkPub> {
    let query = format!(
        "INSERT INTO attestation_secret_ak_pub VALUES ($1, $2) RETURNING {}",
        SecretAkPub::db_table_columns(),
    );
    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(secret.as_slice())
        .bind(ak_pub.as_slice())
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Deletes the record for the given challenge secret, returning its secret and attestation public key.
/// A missing secret returns a database error wrapping `sqlx::Error::RowNotFound`.
pub async fn delete(txn: &mut PgConnection, secret: &Vec<u8>) -> DatabaseResult<SecretAkPub> {
    let query = format!(
        "DELETE FROM attestation_secret_ak_pub WHERE secret = ($1) RETURNING {}",
        SecretAkPub::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(secret.as_slice())
        .fetch_one(txn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

/// Returns the matching challenge if it is at most one hour old.
pub async fn get_by_secret(
    conn: impl DbReader<'_>,
    secret: &Vec<u8>,
) -> DatabaseResult<Option<SecretAkPub>> {
    let query = format!(
        "SELECT {} FROM attestation_secret_ak_pub
         WHERE secret = ($1) AND created_at >= statement_timestamp() - INTERVAL '1 hour'",
        SecretAkPub::db_table_columns(),
    );

    sqlx::query_as(sqlx::AssertSqlSafe(query.as_str()))
        .bind(secret.as_slice())
        .fetch_optional(conn)
        .await
        .map_err(|e| DatabaseError::query(&query, e))
}

#[cfg(test)]
mod tests {
    use super::{get_by_secret, insert};

    #[crate::sqlx_test]
    async fn attestation_challenge_expires_without_another_insert(
        pool: sqlx::PgPool,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut conn = pool.acquire().await?;
        let secret = vec![0x20; 32];
        let ak_pub = vec![0x30, 0x81, 0xfe];
        insert(&mut conn, &secret, &ak_pub).await?;

        for (age_minutes, available) in [(59, true), (61, false)] {
            let update = sqlx::query(
                "UPDATE attestation_secret_ak_pub
                 SET created_at = statement_timestamp() - make_interval(mins => $2)
                 WHERE secret = $1",
            )
            .bind(secret.as_slice())
            .bind(age_minutes)
            .execute(&mut *conn)
            .await?;
            assert_eq!(update.rows_affected(), 1);
            assert_eq!(
                get_by_secret(&mut *conn, &secret).await?.is_some(),
                available,
                "unexpected availability for a {age_minutes}-minute-old challenge"
            );
        }
        Ok(())
    }
}
