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

use axum::body::Body;
use http_body_util::BodyExt;
use hyper::http::StatusCode;
use tower::ServiceExt;

use crate::tests::env::TestEnv;
use crate::tests::{make_test_app, web_request_builder};

async fn get_body(app: &axum::Router, uri: &str) -> String {
    let response = app
        .clone()
        .oneshot(web_request_builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK, "GET {uri}");
    let body_bytes = response
        .into_body()
        .collect()
        .await
        .expect("response body")
        .to_bytes();
    String::from_utf8(body_bytes.to_vec()).expect("valid UTF-8 body")
}

/// Extracts the primary DPU machine ID link from each rendered table row.
fn dpu_ids_from_html(html: &str) -> Vec<String> {
    let tbody = html
        .split_once("<tbody>")
        .and_then(|(_, rest)| rest.split_once("</tbody>"))
        .map(|(tbody, _)| tbody)
        .expect("dpu_versions page renders tbody");

    tbody
        .split("<tr>")
        .skip(1)
        .map(|row| {
            row.split_once("/admin/machine/")
                .and_then(|(_, rest)| rest.split_once('"'))
                .map(|(id, _)| id.to_string())
                .expect("each row links to its DPU machine page")
        })
        .collect()
}

#[crate::sqlx_test]
async fn dpu_versions_pagination_visits_every_dpu_once_in_stable_order(pool: sqlx::PgPool) {
    let env = TestEnv::new(pool).await;
    let (host_a, _) = env.create_ready_managed_host(2).await;
    let (host_b, _) = env.create_ready_managed_host(2).await;

    let mut expected_ids: Vec<String> = host_a
        .dpus
        .iter()
        .chain(host_b.dpus.iter())
        .map(|dpu| dpu.id.to_string())
        .collect();
    expected_ids.sort();
    assert_eq!(expected_ids.len(), 4);

    let app = make_test_app(&env.test_harness);

    let json_body = get_body(&app, "/admin/dpu/versions.json").await;
    let json_rows: Vec<serde_json::Value> =
        serde_json::from_str(&json_body).expect("valid dpu/versions.json");
    let json_ids: Vec<String> = json_rows
        .iter()
        .map(|row| {
            assert!(
                !row["host_machine_id"]
                    .as_str()
                    .unwrap_or_default()
                    .is_empty(),
                "associated host ID should still be populated when fetching DPUs only"
            );
            row["dpu_machine_id"]
                .as_str()
                .expect("dpu_machine_id string")
                .to_string()
        })
        .collect();
    assert_eq!(json_ids, expected_ids);

    // Each page request invokes `find_machines_by_ids` with a fresh HashMap seed;
    // limit=1 forces four independent requests per traversal.
    for traversal in 0..2 {
        let mut seen = Vec::new();
        for page in 0..expected_ids.len() {
            let html = get_body(
                &app,
                &format!("/admin/dpu/versions?limit=1&current_page={page}"),
            )
            .await;
            if page == 0 {
                assert!(html.contains("DPU Versions (4)"));
            }
            let page_ids = dpu_ids_from_html(&html);
            assert_eq!(
                page_ids.len(),
                1,
                "traversal {traversal} page {page} should have 1 DPU"
            );
            seen.extend(page_ids);
        }
        assert_eq!(
            seen, expected_ids,
            "traversal {traversal} must visit every DPU in canonical ID order"
        );
    }
}
