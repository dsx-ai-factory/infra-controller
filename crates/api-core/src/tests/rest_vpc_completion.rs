// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Cross-service coverage for REST recovery after Core commits without a reply.

use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use carbide_resource_pool::PoolDefinitionSource;
use carbide_uuid::network::NetworkSegmentId;
use carbide_uuid::vpc::VpcId;
use eyre::WrapErr;
use model::resource_pool::OwnerType;
use model::resource_pool::allocation::AllocationState;
use model::resource_pool::common::{VNI, VPC_VNI};
use rpc::forge::forge_client::ForgeClient;
use rpc::forge::forge_server::{Forge, ForgeServer};
use sqlx::PgPool;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::net::TcpListener;
use tokio::process::{Child, Command};
use tokio::sync::Notify;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::body::Body;
use tonic::transport::Server;
use tonic::{Code, Request, Status};
use tower::Service;

use crate::tests::common::resource_pool::{RemotePool, RemotePoolFixture};

/// Track which RPCs reached Core and which replies the test interrupted.
#[derive(Default)]
struct CoreRpcCalls {
    create_vpc: AtomicUsize,
    create_segment: AtomicUsize,
    cancel_vpc: AtomicUsize,
    cancel_segment: AtomicUsize,
    delete_segment: AtomicUsize,
    lost_delete_reply: AtomicBool,
    lost_live_settlement: AtomicBool,
    lost_absent_settlement: AtomicBool,
    segment_deleted: Notify,
}

/// Lose the first VPC and segment creates, the first VPC cancellation, and the
/// first segment deletion after Core handles them. Drop one settlement reply after
/// Core records a live subnet and another after it reserves an absent subnet's ID.
#[derive(Clone)]
struct LoseCommittedReplies<S> {
    inner: S,
    calls: Arc<CoreRpcCalls>,
    database: PgPool,
    undispatched_subnet_id: NetworkSegmentId,
    subnet_vpc_id: VpcId,
}

impl<S> Service<http::Request<Body>> for LoseCommittedReplies<S>
where
    S: Service<http::Request<Body>, Response = http::Response<Body>> + Clone + Send + 'static,
    S::Future: Send + 'static,
    S::Error: Send + 'static,
{
    type Response = http::Response<Body>;
    type Error = S::Error;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send>>;

    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        self.inner.poll_ready(cx)
    }

    fn call(&mut self, request: http::Request<Body>) -> Self::Future {
        let lose_reply = match request.uri().path() {
            "/forge.Forge/CreateVpc" => self.calls.create_vpc.fetch_add(1, Ordering::SeqCst) == 0,
            "/forge.Forge/CreateNetworkSegment" => {
                self.calls.create_segment.fetch_add(1, Ordering::SeqCst) == 0
            }
            _ => false,
        };
        let cancel_vpc = request.uri().path() == "/forge.Forge/CancelVpcCreation"
            && self.calls.cancel_vpc.fetch_add(1, Ordering::SeqCst) == 0;
        let cancel_segment = request.uri().path() == "/forge.Forge/CancelNetworkSegmentCreation";
        let deleting = request.uri().path() == "/forge.Forge/DeleteNetworkSegment";
        let calls = self.calls.clone();
        // Keep the service whose readiness was checked for this request.
        let database = self.database.clone();
        let undispatched_subnet_id = self.undispatched_subnet_id;
        let subnet_vpc_id = self.subnet_vpc_id;
        let replacement = self.inner.clone();
        let mut inner = std::mem::replace(&mut self.inner, replacement);
        Box::pin(async move {
            let response = inner.call(request).await?;
            if cancel_segment || deleting {
                let counter = if cancel_segment {
                    &calls.cancel_segment
                } else {
                    &calls.delete_segment
                };
                counter.fetch_add(1, Ordering::SeqCst);
            }
            // Only successful replies can confirm the change we intend to lose.
            // Older saved rows must not hide a refusal from this request.
            if Status::from_header_map(response.headers())
                .is_some_and(|status| status.code() != Code::Ok)
            {
                return Ok(response);
            }
            if lose_reply {
                return Ok(Status::unavailable("test lost the committed create reply").into_http());
            }
            // Verify the committed change before substituting a lost reply.
            let lose_committed_reply = if cancel_vpc {
                sqlx::query_scalar("SELECT count(*) = 1 FROM vpc_creation_requests WHERE cancelled")
                    .fetch_one(&database)
                    .await
            } else if cancel_segment {
                sqlx::query_as::<_, (bool, bool)>(
                    "SELECT EXISTS(
                        SELECT 1 FROM cancelled_network_segment_creations c
                        JOIN network_segments s ON s.id = c.segment_id AND s.vpc_id = c.vpc_id
                        JOIN network_prefixes p ON p.segment_id = s.id AND p.prefix = c.prefix
                        WHERE s.name = 'lost-reply-subnet' AND s.deleted IS NULL
                     ), EXISTS(
                        SELECT 1 FROM cancelled_network_segment_creations c
                        WHERE c.segment_id = $1 AND c.vpc_id = $2 AND c.prefix = '192.0.5.0/25'::cidr
                          AND NOT EXISTS (SELECT 1 FROM network_segments s WHERE s.id = c.segment_id)
                     )",
                )
                .bind(undispatched_subnet_id)
                .bind(subnet_vpc_id)
                .fetch_one(&database)
                .await
                .map(|(live, absent)| {
                    (live && !calls.lost_live_settlement.swap(true, Ordering::SeqCst))
                        || (absent && !calls.lost_absent_settlement.swap(true, Ordering::SeqCst))
                })
            } else if deleting {
                sqlx::query_scalar(
                    "SELECT EXISTS(
                        SELECT 1 FROM cancelled_network_segment_creations c
                        JOIN network_segments s ON s.id = c.segment_id AND s.vpc_id = c.vpc_id
                        WHERE s.name = 'lost-reply-subnet' AND c.prefix = '192.0.4.0/24'::cidr
                          AND s.deleted IS NOT NULL
                    )",
                )
                .fetch_one(&database)
                .await
                .map(|deleted| deleted && !calls.lost_delete_reply.swap(true, Ordering::SeqCst))
            } else {
                Ok(false)
            };
            match lose_committed_reply {
                Ok(true) if deleting => {
                    calls.segment_deleted.notify_one();
                    return Ok(
                        Status::unavailable("test lost the committed subnet delete reply")
                            .into_http(),
                    );
                }
                Ok(true) => {
                    return Ok(
                        Status::unavailable("test lost the committed settlement reply").into_http(),
                    );
                }
                Ok(false) => {}
                Err(error) => {
                    return Ok(
                        Status::internal(format!("checking the saved segment: {error}"))
                            .into_http(),
                    );
                }
            }
            Ok(response)
        })
    }
}

/// Wait for Make while the controller removes the subnet. On any failure, stop
/// the process group so Go and Temporal cannot outlive the test.
async fn wait_for_proof(
    mut child: Child,
    drain: impl Future<Output = eyre::Result<()>>,
) -> eyre::Result<()> {
    let group = child.id().expect("spawned Go proof process group");
    let child_wait = async {
        let status = child.wait().await?;
        eyre::ensure!(status.success(), "REST completion proof failed: {status}");
        Ok(())
    };
    let proof = async { tokio::try_join!(child_wait, drain) };
    let error = match tokio::time::timeout(Duration::from_secs(300), proof).await {
        Ok(Ok(_)) => return Ok(()),
        Ok(Err(error)) => error,
        Err(_) => eyre::eyre!("REST proof timed out"),
    };
    let kill = tokio::time::timeout(
        Duration::from_secs(5),
        Command::new("bash")
            .env_remove("BASH_ENV")
            .args([
                "-c",
                // A failed Make may already have exited with all its descendants.
                r#"kill -KILL -- "$1" 2>/dev/null || ! kill -0 -- "$1" 2>/dev/null"#,
                "rest-proof-cleanup",
                &format!("-{group}"),
            ])
            .kill_on_drop(true)
            .status(),
    )
    .await;
    let joined = tokio::time::timeout(Duration::from_secs(5), child.kill()).await;
    match (kill, joined) {
        (Ok(Ok(status)), Ok(Ok(()))) if status.success() => Err(error),
        (kill, joined) => Err(error.wrap_err(format!(
            "REST proof group cleanup: {kill:?}; child join: {joined:?}"
        ))),
    }
}

/// Both a drain failure and a nonzero Make exit must close the descendant's stdout pipe.
#[tokio::test]
async fn failed_rest_completion_stops_process_group() -> eyre::Result<()> {
    for (script, cause) in [
        // The controller fails while the group leader is still waiting for its child.
        ("sleep 30 & echo drain; wait", "injected drain failure"),
        // The group leader exits while the controller is still waiting for deletion.
        (
            "sleep 30 & exit 17",
            "REST completion proof failed: exit status: 17",
        ),
    ] {
        let mut child = Command::new("bash")
            .env_remove("BASH_ENV")
            .args(["-c", script])
            .stdout(Stdio::piped())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        let mut output = BufReader::new(child.stdout.take().expect("piped child stdout")).lines();
        // Both scripts start the descendant before signaling failure. Its copy of stdout stays open.
        let drain = async {
            eyre::ensure!(
                output.next_line().await?.as_deref() == Some("drain"),
                "missing drain signal"
            );
            eyre::bail!("injected drain failure");
        };
        let error = wait_for_proof(child, drain).await.unwrap_err();
        assert_eq!(error.to_string(), cause);
        // Only terminating the descendant closes its copy of the pipe.
        assert!(
            tokio::time::timeout(Duration::from_secs(5), output.next_line())
                .await??
                .is_none()
        );
    }
    Ok(())
}

/// Keeps Core and its provider real while Go exercises its actual REST handler,
/// Site workflow/activity, durable Temporal history, and reconstructed recovery.
/// Run `make core/tests TEST_ARGS='-p carbide-api-core rest_vpc_completion -- --ignored'`.
/// The helper supplies private PostgreSQL, DATABASE_URL, CORE_TEST_POSTGRES_CONTAINER
/// and REPO_ROOT; Go and the Temporal dev-server download must be available.
/// Ordinary suites do not select this test.
#[test]
#[ignore = "cross-service proof; requires the isolated Core test helper and Go"]
fn rest_vpc_completion_after_lost_reply() -> eyre::Result<()> {
    let args = sqlx::testing::TestArgs::new(concat!(
        module_path!(),
        "::rest_vpc_completion_after_lost_reply"
    ));
    let test_fn: fn(PgPool) -> _ = rest_vpc_completion;
    // Match Core's worker stack: the generated gRPC dispatcher exceeds libtest's default.
    std::thread::Builder::new()
        .stack_size(8 * 1024 * 1024)
        .spawn(move || sqlx_testing::TestFn::run_test(test_fn, args))
        .unwrap()
        .join()
        .expect("REST completion test panicked")
}

/// Serves Core while REST recovers the original VPC and subnet after losing their replies.
async fn rest_vpc_completion(database: PgPool) -> eyre::Result<()> {
    let database_url = url::Url::parse(
        &std::env::var("DATABASE_URL")
            .wrap_err("DATABASE_URL is required by the isolated test helper")?,
    )?;
    let port = database_url
        .port()
        .ok_or_else(|| eyre::eyre!("private PostgreSQL port missing"))?;
    let container = std::env::var("CORE_TEST_POSTGRES_CONTAINER")
        .wrap_err("CORE_TEST_POSTGRES_CONTAINER is required by the isolated test helper")?;
    let database_user = database.connect_options().get_username().to_owned();
    let mut fixture = RemotePoolFixture::start_with(
        database,
        &[
            RemotePool {
                name: VPC_VNI,
                start: 20_001,
                auto_assign: true,
            },
            RemotePool {
                name: VNI,
                start: 50_001,
                auto_assign: true,
            },
        ],
        None,
    )
    .await?;
    // The default-VPC proof and the subnet proof each create their own VPC,
    // alongside the original VPC whose creation reply is lost.
    fixture
        .definitions
        .get_mut(VPC_VNI)
        .expect("VPC fixture")
        .ranges[0]
        .end = "20004".into();
    fixture
        .initialize(PoolDefinitionSource::SeedConfiguration)
        .await?;
    fixture
        .env
        .api
        .create_tenant(Request::new(rpc::forge::CreateTenantRequest {
            organization_id: "rest-completion-tenant".into(),
            routing_profile_type: Some("INTERNAL".into()),
            metadata: Some(rpc::Metadata {
                name: "REST completion tenant".into(),
                ..Default::default()
            }),
        }))
        .await?;

    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let address = listener.local_addr()?;
    let calls = Arc::new(CoreRpcCalls::default());
    let rpc_calls = calls.clone();
    let database = fixture.env.pool.clone();
    let subnet_vpc_id = VpcId::new();
    let undispatched_subnet_id = NetworkSegmentId::new();
    let layer = tower::layer::layer_fn(move |inner| LoseCommittedReplies {
        inner,
        calls: rpc_calls.clone(),
        database: database.clone(),
        undispatched_subnet_id,
        subnet_vpc_id,
    });
    let mut controller = super::network_segment_remote::segment_controller(&fixture)?;
    let cancel = fixture.cancel.child_token();
    let shutdown = cancel.clone();
    let api = fixture.env.api.clone();
    let mut server = tokio::spawn(async move {
        Server::builder()
            .layer(layer)
            .add_service(ForgeServer::from_arc(api))
            .serve_with_incoming_shutdown(TcpListenerStream::new(listener), shutdown.cancelled())
            .await
    });

    // Reuse this invocation's private PostgreSQL container. Go's fixture uses
    // its separate nicotest database, leaving Core's SQLx database unchanged.
    let vpc_id: VpcId = uuid::Uuid::new_v4().to_string().parse()?;
    let result: eyre::Result<()> = async {
        // The parent removes Go's Temporal binary and database even when a
        // failed drain requires killing the child before its t.TempDir cleanup.
        let go_tmp = tempfile::tempdir()?;
        let child = Command::new("make")
            .current_dir(std::env::var("REPO_ROOT").wrap_err("REPO_ROOT is required by the isolated test helper")?)
            .arg("rest-api/test-api")
            .arg(format!("POSTGRES_CONTAINER_NAME={container}"))
            .arg(format!("POSTGRES_PORT={port}"))
            .arg(format!("POSTGRES_USER={database_user}"))
            .arg("POSTGRES_DB=postgres")
            .arg("TEST_PACKAGES=./pkg/api/handler -run=TestCreateVPCHandler_Handle/live_Core_completion")
            .env("TMPDIR", go_tmp.path())
            .env("PGPORT", port.to_string())
            .env("PGUSER", &database_user)
            // This helper uses its private host port, including when launched by CI.
            .env("CI", "false")
            .env("NICO_TEST_CORE_ENDPOINT", address.to_string())
            .env("NICO_TEST_VPC_ID", vpc_id.to_string())
            .env("NICO_TEST_SUBNET_VPC_ID", subnet_vpc_id.to_string())
            .env("NICO_TEST_UNDISPATCHED_SUBNET_ID", undispatched_subnet_id.to_string())
            .process_group(0)
            .kill_on_drop(true)
            .spawn()?;
        // Only advance the controller once the Site DELETE has reached Core. This
        // leaves the original Provisioning state visible to the REST recovery test.
        let drain = async {
            calls.segment_deleted.notified().await;
            // The original tombstone now satisfies the relay's DELETE predicate.
            // Re-arm the drop and check that a different missing ID still gets Core's refusal.
            eyre::ensure!(calls.lost_delete_reply.swap(false, Ordering::SeqCst), "the original delete reply was not lost");
            tokio::time::timeout(Duration::from_secs(5), async {
                let mut client = ForgeClient::connect(format!("http://{address}")).await?;
                let missing_id = NetworkSegmentId::new();
                let refusal = client.delete_network_segment(rpc::forge::NetworkSegmentDeletionRequest {
                    id: Some(missing_id),
                })
                .await
                .err()
                .ok_or_else(|| eyre::eyre!("accepted deletion of missing segment {missing_id}"))?;
                eyre::ensure!(refusal.code() == Code::NotFound, "{refusal}");
                eyre::ensure!(refusal.message().contains(&missing_id.to_string()), "{refusal}");
                Ok::<(), eyre::Report>(())
            })
            .await
            .wrap_err("missing segment deletion probe timed out")??;
            eyre::ensure!(!calls.lost_delete_reply.swap(true, Ordering::SeqCst), "a refused DELETE consumed the armed reply loss");

            while db::network_segment::segment_exists(&fixture.env.pool, "lost-reply-subnet").await? {
                controller.run_single_iteration_ext(false).await;
            }
            Ok::<(), eyre::Report>(())
        };
        wait_for_proof(child, drain).await?;

        // Go already lost a reply after Core reserved the absent subnet's ID.
        // Re-arm that injection and settle a different claim for the same UUID.
        tokio::time::timeout(Duration::from_secs(5), async {
            eyre::ensure!(
                calls.lost_absent_settlement.swap(false, Ordering::SeqCst),
                "the absent settlement reply was not lost",
            );
            let reserved: bool = sqlx::query_scalar(
                "SELECT EXISTS(
                    SELECT 1 FROM cancelled_network_segment_creations
                    WHERE segment_id = $1 AND vpc_id = $2 AND prefix = '192.0.5.0/25'::cidr
                 )",
            )
            .bind(undispatched_subnet_id)
            .bind(subnet_vpc_id)
            .fetch_one(&fixture.env.pool)
            .await?;
            eyre::ensure!(reserved, "missing cancellation for original subnet {undispatched_subnet_id}");
            let mut client = ForgeClient::connect(format!("http://{address}")).await?;
            let refusal = client
                .cancel_network_segment_creation(rpc::forge::CancelNetworkSegmentCreationRequest {
                    id: Some(undispatched_subnet_id),
                    vpc_id: Some(subnet_vpc_id),
                    prefix: "192.0.6.0/25".into(),
                })
                .await
                .err()
                .ok_or_else(|| eyre::eyre!("accepted a different claim for settled segment {undispatched_subnet_id}"))?;
            eyre::ensure!(refusal.code() == Code::FailedPrecondition, "{refusal}");
            eyre::ensure!(
                refusal.message().contains("settled for a different subnet claim"),
                "{refusal}",
            );
            eyre::ensure!(
                !calls.lost_absent_settlement.load(Ordering::SeqCst),
                "a saved reservation turned a refusal into another lost reply",
            );
            Ok::<(), eyre::Report>(())
        })
        .await
        .wrap_err("conflicting settlement probe timed out")??;
        Ok(())
    }
    .await;
    cancel.cancel();
    let server_result = match tokio::time::timeout(Duration::from_secs(5), &mut server).await {
        Ok(result) => result
            .wrap_err("join REST completion test server")
            .and_then(|result| result.wrap_err("serve REST completion test requests")),
        Err(error) => {
            server.abort();
            let joined = tokio::time::timeout(Duration::from_secs(5), server).await;
            Err(eyre::Report::from(error).wrap_err(format!(
                "REST completion test server shutdown timed out; aborted task: {joined:?}"
            )))
        }
    };
    if let Err(error) = server_result {
        let error = match result {
            Err(probe_error) => {
                probe_error.wrap_err(format!("server cleanup also failed: {error}"))
            }
            Ok(()) => error,
        };
        let cleanup = fixture.stop().await;
        return match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => {
                Err(error.wrap_err(format!("fixture cleanup also failed: {cleanup_error}")))
            }
        };
    }
    if let Err(error) = result {
        let cleanup = fixture.stop().await;
        return match cleanup {
            Ok(()) => Err(error),
            Err(cleanup_error) => {
                Err(error.wrap_err(format!("fixture cleanup also failed: {cleanup_error}")))
            }
        };
    }

    // Three VPC creates succeed. A delayed create after confirmed cancellation
    // must fail before another provider allocation.
    assert_eq!(calls.create_vpc.load(Ordering::SeqCst), 4);
    // Only the original subnet and its fresh replacement allocate a VNI. The
    // old UUID is replayed once between physical deletion and cloud settlement.
    assert_eq!(calls.create_segment.load(Ordering::SeqCst), 3);
    assert_eq!(calls.cancel_vpc.load(Ordering::SeqCst), 2);
    // Both results retry a lost reply; the final mismatched claim is refused.
    assert_eq!(calls.cancel_segment.load(Ordering::SeqCst), 5);
    // The missing-ID probe and the committed subnet deletion both reached Core.
    assert_eq!(calls.delete_segment.load(Ordering::SeqCst), 2);
    assert!(calls.lost_delete_reply.load(Ordering::SeqCst));
    assert!(calls.lost_live_settlement.load(Ordering::SeqCst));
    assert_eq!(fixture.provider.allocations.load(Ordering::SeqCst), 5);
    let saved = db::resource_pool::remote::latest_for_owner_slot(
        &fixture.env.pool,
        OwnerType::Vpc,
        &vpc_id.to_string(),
        "vni",
    )
    .await?
    .expect("original VPC assignment");
    assert_eq!(saved.state, AllocationState::Attached);
    let count: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations
         WHERE owner_id = $1 AND remote_request->>'slot' = 'vni'",
    )
    .bind(vpc_id.to_string())
    .fetch_one(&fixture.env.pool)
    .await?;
    assert_eq!(count, 1);
    let attached: i64 = sqlx::query_scalar(
        "SELECT count(*) FROM resource_pool_allocations
         WHERE remote_request->>'slot' = 'vni' AND state = 'attached'",
    )
    .fetch_one(&fixture.env.pool)
    .await?;
    // Only the three VPCs and the replacement subnet still have attached VNIs.
    assert_eq!(attached, 4);
    fixture.stop().await
}
