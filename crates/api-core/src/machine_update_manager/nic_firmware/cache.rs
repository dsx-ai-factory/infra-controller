// SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
// SPDX-License-Identifier: Apache-2.0

//! Prepare idle-rollout images with the cache already serving Scout downloads.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use carbide_firmware::{ArtifactDigest, CacheError, CacheLookup, FirmwareArtifactCache};
use carbide_uuid::machine::HostMachineId;
use chrono::{DateTime, Utc};
use db::DbSessionGuard;
use model::machine::nic_firmware::NicFirmwarePhase;
use model::nic_firmware::NicFirmwareArtifact;
use tokio::sync::Semaphore;
use tokio::task::{AbortHandle, JoinSet};

use super::super::MachineUpdateManager;
use super::{IdleCandidate, warming_indices};
use crate::{CarbideError, CarbideResult};

// Bound SQL preparation, including checkout and retention acquisition, separately
// from COMMIT after physical cache access. Cache-owned hashing and transfers can
// finish between manager passes; cancelling a pass must not discard that progress.
const PREPARATION_TIMEOUT: Duration = Duration::from_secs(5);
const RELEASE_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_WARM_TASKS: usize = 2;
const WAITING_FOR_ARTIFACTS: &str = "waiting for firmware artifacts in the site cache";

/// Best-effort preparation never reserves a host or promises simultaneous cache
/// residency. Scout's authenticated endpoint still verifies or fetches each file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum WarmStatus {
    Ready,
    Pending(&'static str),
}

/// Progress is valid only for the same pending request and exact source plan.
#[derive(Clone, PartialEq, Eq)]
struct WarmKey {
    host: HostMachineId,
    requested_at: DateTime<Utc>,
    artifacts: Vec<NicFirmwareArtifact>,
}

struct WarmRecord {
    key: WarmKey,
    remaining: Vec<NicFirmwareArtifact>,
    verified_sizes: Vec<u64>,
    task: Option<AbortHandle>,
    diagnostic: &'static str,
}

struct WarmProgress {
    remaining: Vec<NicFirmwareArtifact>,
    verified_sizes: Vec<u64>,
    diagnostic: &'static str,
}

/// The same limits used to construct the shared cache and its downloader.
#[derive(Clone, Copy)]
struct CacheLimits {
    capacity_bytes: u64,
    max_download_bytes: u64,
}

impl CacheLimits {
    /// A saved operation retains all selected digests. Any missing image must
    /// fit the downloader's full reservation while the other images remain.
    /// This checks only the candidate's own set, not simultaneous residency or
    /// space temporarily occupied by other operations and readers.
    ///
    /// # Arguments
    /// * `verified_sizes` - Verified lengths, once per distinct selected digest.
    fn warmed_status(self, verified_sizes: &[u64]) -> WarmStatus {
        let Some(smallest) = verified_sizes.iter().copied().min() else {
            return WarmStatus::Ready;
        };
        if verified_sizes
            .iter()
            .any(|size| *size > self.max_download_bytes)
        {
            return WarmStatus::Pending(
                "selected firmware image exceeds firmware_global.downloads.max_download_bytes",
            );
        }
        let total_bytes: u128 = verified_sizes.iter().map(|size| u128::from(*size)).sum();
        let refill_bytes = total_bytes - u128::from(smallest) + u128::from(self.max_download_bytes);
        if refill_bytes > u128::from(self.capacity_bytes) {
            return WarmStatus::Pending(
                "increase firmware_global.nic_firmware_cache_capacity_bytes to allow refilling the selected firmware images",
            );
        }
        WarmStatus::Ready
    }
}

/// Own active tasks and metadata for only the current pending candidate set.
/// A changed or withdrawn request discards its progress and aborts its wrapper;
/// registered physical work remains owned and drained by FirmwareArtifactCache.
/// JoinSet also aborts wrappers if the manager is dropped unexpectedly.
#[derive(Default)]
pub(in crate::machine_update_manager) struct Warming {
    records: HashMap<HostMachineId, WarmRecord>,
    tasks: JoinSet<(WarmKey, WarmProgress)>,
}

impl MachineUpdateManager {
    /// Consume prior cache results and start bounded preparation for current idle
    /// requests. New results are consumed on the next ordinary manager pass.
    /// Successful digests are not rehashed each pass, and readers are released
    /// one at a time so a large plan does not exhaust the cache's reader slots.
    ///
    /// # Arguments
    /// * `candidates` - Freshly assessed Ready requests, in request order.
    pub(super) fn warm_idle_candidates(
        &self,
        candidates: &[IdleCandidate],
    ) -> CarbideResult<HashMap<HostMachineId, WarmStatus>> {
        let mut statuses = HashMap::new();
        let mut keys = Vec::new();
        for candidate in candidates {
            if candidate.operation.delivery_mode.is_direct() {
                statuses.insert(candidate.host.id, WarmStatus::Ready);
                continue;
            }
            if candidate.operation.validate().is_err() {
                return Err(CarbideError::internal(
                    "invalid NIC firmware warming operation".into(),
                ));
            }
            keys.push(WarmKey {
                host: candidate.host.id,
                requested_at: candidate.requested_at,
                artifacts: candidate
                    .operation
                    .targets
                    .iter()
                    .flat_map(|target| {
                        std::iter::once(target.resolution.entry.image.clone())
                            .chain(target.resolution.entry.device_config.clone())
                    })
                    .collect(),
            });
        }
        statuses.extend(
            self.nic_firmware_warming
                .lock()
                .expect("NIC warming state")
                .reconcile(
                    &self.database_connection,
                    self.firmware_artifact_cache.as_ref(),
                    &self.nic_firmware_warm_requests,
                    &keys,
                    &self.nic_warm_cursor,
                    CacheLimits {
                        capacity_bytes: self
                            .config
                            .firmware_global
                            .nic_firmware_cache_capacity_bytes,
                        max_download_bytes: self
                            .config
                            .firmware_global
                            .downloads
                            .max_download_bytes,
                    },
                ),
        );
        Ok(statuses)
    }

    /// Discard progress when new requests cannot run. Cache-owned physical work
    /// still settles, while its wrapper no longer retains a future result.
    pub(in crate::machine_update_manager) fn clear_nic_warming(&self) {
        let mut warming = self.nic_firmware_warming.lock().expect("NIC warming state");
        warming.records.clear();
        warming.tasks.abort_all();
        warming.harvest();
    }

    /// Remove an admitted request's optional warming metadata immediately.
    ///
    /// # Arguments
    /// * `host` - Host whose firmware reservation has committed.
    pub(super) fn forget_nic_warming(&self, host: HostMachineId) {
        let mut warming = self.nic_firmware_warming.lock().expect("NIC warming state");
        if let Some(record) = warming.records.remove(&host)
            && let Some(task) = record.task
        {
            task.abort();
        }
        warming.harvest();
    }

    /// Abort and join wrapper tasks on normal manager shutdown. Their cache
    /// handoffs, if any, remain part of the shared cache's shutdown lifecycle.
    pub(in crate::machine_update_manager) async fn shutdown_nic_warming(&self) {
        let mut tasks = {
            let mut warming = self.nic_firmware_warming.lock().expect("NIC warming state");
            warming.records.clear();
            std::mem::take(&mut warming.tasks)
        };
        tasks.abort_all();
        while let Some(result) = tasks.join_next().await {
            if let Err(error) = result
                && error.is_panic()
            {
                std::panic::resume_unwind(error.into_panic());
            }
        }
    }
}

impl Warming {
    /// Reap every completed task before selecting more work, regardless of the
    /// warming cursor. Keep metadata only while the exact candidate still exists.
    /// Pending or failed attempts free their task slots for the rotating queue.
    fn reconcile(
        &mut self,
        pool: &sqlx::PgPool,
        cache: Option<&FirmwareArtifactCache>,
        requests: &Arc<Semaphore>,
        keys: &[WarmKey],
        cursor: &AtomicUsize,
        limits: CacheLimits,
    ) -> HashMap<HostMachineId, WarmStatus> {
        self.harvest();
        let current: HashMap<_, _> = keys.iter().map(|key| (key.host, key)).collect();
        self.records.retain(|host, record| {
            if current.get(host).is_some_and(|key| **key == record.key) {
                true
            } else {
                if let Some(task) = &record.task {
                    task.abort();
                }
                false
            }
        });
        for key in keys {
            self.records.entry(key.host).or_insert_with(|| {
                let mut seen = HashSet::new();
                let remaining = key
                    .artifacts
                    .iter()
                    .filter(|artifact| seen.insert(&artifact.sha256))
                    .cloned()
                    .collect();
                WarmRecord {
                    key: key.clone(),
                    remaining,
                    verified_sizes: Vec::new(),
                    task: None,
                    diagnostic: WAITING_FOR_ARTIFACTS,
                }
            });
        }
        let Some(cache) = cache else {
            return keys
                .iter()
                .map(|key| {
                    (
                        key.host,
                        WarmStatus::Pending("waiting for the firmware artifact cache"),
                    )
                })
                .collect();
        };
        let start = cursor.load(Ordering::Relaxed);
        for index in warming_indices(keys.len(), start) {
            if self.tasks.len() >= MAX_WARM_TASKS {
                break;
            }
            cursor.store((index + 1) % keys.len(), Ordering::Relaxed);
            let record = self
                .records
                .get_mut(&keys[index].host)
                .expect("current warming record");
            if record.remaining.is_empty() || record.task.is_some() {
                continue;
            }
            let pool = pool.clone();
            let cache = cache.clone();
            let requests = requests.clone();
            let key = record.key.clone();
            let remaining = record.remaining.clone();
            let verified_sizes = record.verified_sizes.clone();
            record.task = Some(self.tasks.spawn(async move {
                let progress = warm_remaining(
                    &pool,
                    &cache,
                    &requests,
                    key.host,
                    remaining,
                    verified_sizes,
                )
                .await;
                (key, progress)
            }));
        }
        self.records
            .iter()
            .map(|(host, record)| {
                let status = if record.remaining.is_empty() {
                    limits.warmed_status(&record.verified_sizes)
                } else {
                    WarmStatus::Pending(record.diagnostic)
                };
                (*host, status)
            })
            .collect()
    }

    /// Completed results stay bounded by the task limit until an ordinary pass
    /// observes them. A worker panic keeps its normal JoinSet failure semantics.
    fn harvest(&mut self) {
        while let Some(result) = self.tasks.try_join_next() {
            match result {
                Ok((key, progress)) => {
                    if let Some(record) = self.records.get_mut(&key.host)
                        && record.key == key
                    {
                        record.remaining = progress.remaining;
                        record.verified_sizes = progress.verified_sizes;
                        record.diagnostic = progress.diagnostic;
                        record.task = None;
                    }
                }
                Err(error) if error.is_panic() => std::panic::resume_unwind(error.into_panic()),
                Err(_) => {}
            }
        }
    }
}

/// Open remaining digests in sequence and release each verified reader before
/// opening another. Stop at the first pending transfer: the next manager pass
/// resumes there. Remember lengths to check refill capacity after verification
/// without pinning every reader or rehashing completed images on each pass.
async fn warm_remaining(
    pool: &sqlx::PgPool,
    cache: &FirmwareArtifactCache,
    requests: &Arc<Semaphore>,
    host: HostMachineId,
    artifacts: Vec<NicFirmwareArtifact>,
    mut verified_sizes: Vec<u64>,
) -> WarmProgress {
    let mut remaining = artifacts.into_iter();
    while let Some(artifact) = remaining.next() {
        let diagnostic = match warm_artifact(pool, cache, requests, &artifact).await {
            Ok(CacheLookup::Ready(reader)) => {
                verified_sizes.push(reader.content_length());
                drop(reader);
                continue;
            }
            Ok(CacheLookup::Pending) => WAITING_FOR_ARTIFACTS,
            Err(error) => {
                tracing::warn!(machine_id = %host, error_category = error.category(), "Idle NIC update is waiting for firmware artifacts");
                error.diagnostic()
            }
        };
        return WarmProgress {
            remaining: std::iter::once(artifact).chain(remaining).collect(),
            verified_sizes,
            diagnostic,
        };
    }
    WarmProgress {
        remaining: Vec::new(),
        verified_sizes,
        diagnostic: WAITING_FOR_ARTIFACTS,
    }
}

/// Bound checkout and the coherent SQL read, then transfer exclusion to the
/// cache. Verification after handoff is owned work, not a per-pass timeout.
async fn warm_artifact(
    pool: &sqlx::PgPool,
    cache: &FirmwareArtifactCache,
    requests: &Arc<Semaphore>,
    artifact: &NicFirmwareArtifact,
) -> Result<CacheLookup, WarmError> {
    let digest = artifact
        .sha256
        .parse::<ArtifactDigest>()
        .map_err(WarmError::Cache)?;
    let Ok(permit) = requests.clone().try_acquire_owned() else {
        return Ok(CacheLookup::Pending);
    };
    let (worker, session, retained) = tokio::time::timeout(PREPARATION_TIMEOUT, async {
        // Connection checkout can itself need a blocking thread. Do it before
        // preparing a cache worker that can park on that same thread pool.
        let mut session = DbSessionGuard::acquire(pool)
            .await
            .map_err(WarmError::Database)?;
        let worker = cache
            .prepare_open(Arc::new(permit))
            .map_err(WarmError::Cache)?;
        session
            .begin_retention_read(PREPARATION_TIMEOUT)
            .await
            .map_err(WarmError::Database)?;
        db::nic_firmware_artifact::lock_retention(session.as_pgconn())
            .await
            .map_err(WarmError::Database)?;
        let operations = db::machine::find_host_nic_firmware_operations(session.as_pgconn())
            .await
            .map_err(WarmError::Database)?;
        let mut retained = HashSet::from([digest]);
        for (_, operation) in operations {
            operation
                .validate()
                .map_err(|_| WarmError::InvalidOperation)?;
            if matches!(operation.phase, NicFirmwarePhase::Failed { .. }) {
                continue;
            }
            for target in operation.targets {
                let entry = target.resolution.entry;
                for retained_artifact in std::iter::once(entry.image).chain(entry.device_config) {
                    retained.insert(retained_artifact.sha256.parse().map_err(WarmError::Cache)?);
                }
            }
        }
        Ok::<_, WarmError>((worker, session, retained))
    })
    .await
    .map_err(|_| WarmError::PreparationTimeout)??;
    // This snapshot protects the requested digest and admitted operations during
    // this open. It does not pin other candidates' files across manager passes.
    let release = async move {
        match tokio::time::timeout(RELEASE_TIMEOUT, session.commit_retention_read()).await {
            Ok(Ok(())) => Ok(()),
            _ => Err(CacheError::RetentionLockRelease),
        }
    };
    worker
        .open(&artifact.url, digest, retained, release)
        .await
        .map_err(WarmError::Cache)
}

enum WarmError {
    Database(db::DatabaseError),
    Cache(CacheError),
    InvalidOperation,
    PreparationTimeout,
}

impl WarmError {
    /// Return a stable diagnostic category without exposing artifact URLs.
    fn category(&self) -> &'static str {
        match self {
            Self::Database(db::DatabaseError::Sqlx(error)) => match &error.source {
                sqlx::Error::PoolTimedOut => "pool_timeout",
                sqlx::Error::PoolClosed => "pool_closed",
                sqlx::Error::ColumnDecode { .. } | sqlx::Error::Decode(_) => "decode",
                _ => "database",
            },
            Self::Database(_) => "database",
            Self::Cache(CacheError::Capacity) => "capacity",
            Self::Cache(CacheError::Download(_)) => "download",
            Self::Cache(CacheError::Cancelled) => "cancelled",
            Self::Cache(CacheError::Io(_)) => "cache_io",
            Self::Cache(CacheError::RetentionLockRelease) => "retention_commit",
            Self::Cache(_) | Self::InvalidOperation => "invalid_artifact",
            Self::PreparationTimeout => "preparation_timeout",
        }
    }

    /// Explain a retry without exposing persisted URLs or arbitrary database text.
    fn diagnostic(&self) -> &'static str {
        match self {
            Self::Cache(CacheError::Capacity) => "waiting for site firmware cache capacity",
            Self::Cache(CacheError::Download(_)) => {
                "waiting to retry a site firmware artifact download"
            }
            Self::Cache(CacheError::Cancelled) => "waiting for the site firmware cache to resume",
            Self::Cache(CacheError::Io(_)) => "waiting to retry site firmware cache I/O",
            Self::InvalidOperation
            | Self::Cache(
                CacheError::InvalidDigest | CacheError::InvalidSource | CacheError::InvalidCapacity,
            ) => "waiting for valid site firmware artifact data",
            Self::Database(_)
            | Self::PreparationTimeout
            | Self::Cache(CacheError::RetentionLockRelease) => {
                "waiting to read site firmware artifact retention"
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::Router;
    use axum::extract::State;
    use axum::http::StatusCode;
    use carbide_firmware::FirmwareDownloader;
    use carbide_firmware::downloader::FirmwareDownloadConfig;
    use carbide_uuid::machine::{MachineId, MachineIdSource, MachineType};
    use sha2::{Digest, Sha256};
    use tokio_util::sync::CancellationToken;

    use super::*;

    struct Fixture {
        directory: tempfile::TempDir,
        cache: FirmwareArtifactCache,
        tasks: JoinSet<()>,
        cancel: CancellationToken,
        requests: Arc<Semaphore>,
        cursor: AtomicUsize,
        warming: Warming,
        limits: CacheLimits,
    }

    impl Fixture {
        /// Own the same cache lifecycle used by the manager, with small files
        /// and independent preparation permits instead of hardware fixtures.
        fn new(capacity: u64) -> Self {
            let directory = tempfile::tempdir().unwrap();
            let downloader = FirmwareDownloader::with_config(
                FirmwareDownloadConfig {
                    max_concurrent_downloads: 2,
                    max_download_bytes: 64,
                    ..Default::default()
                },
                carbide_instrument::Instrumentation::from_meter_provider(
                    &opentelemetry::metrics::noop::NoopMeterProvider::new(),
                ),
            )
            .unwrap();
            let cancel = CancellationToken::new();
            let mut tasks = JoinSet::new();
            let cache = FirmwareArtifactCache::new(
                directory.path().to_path_buf(),
                capacity,
                downloader,
                cancel.clone(),
                &mut tasks,
            )
            .unwrap();
            Self {
                directory,
                cache,
                tasks,
                cancel,
                requests: Arc::new(Semaphore::new(MAX_WARM_TASKS)),
                cursor: AtomicUsize::new(0),
                warming: Warming::default(),
                limits: CacheLimits {
                    capacity_bytes: capacity,
                    max_download_bytes: 64,
                },
            }
        }

        /// Populate a readable cache entry to exercise hashing independently of
        /// origin transfers. The real cache discovers and validates these bytes.
        fn cached(&self, image: &[u8]) -> NicFirmwareArtifact {
            let sha256 = hex::encode(Sha256::digest(image));
            let directory = self.directory.path().join("digest-v1");
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(directory.join(&sha256), image).unwrap();
            NicFirmwareArtifact {
                url: format!("http://127.0.0.1:1/{sha256}").parse().unwrap(),
                sha256,
            }
        }

        fn pass(
            &mut self,
            pool: &sqlx::PgPool,
            keys: &[WarmKey],
        ) -> HashMap<HostMachineId, WarmStatus> {
            let statuses = self.warming.reconcile(
                pool,
                Some(&self.cache),
                &self.requests,
                keys,
                &self.cursor,
                self.limits,
            );
            assert!(
                self.warming.tasks.len() <= MAX_WARM_TASKS,
                "wrapper tasks and unharvested results share one bound"
            );
            assert!(
                self.warming.records.len() <= keys.len(),
                "metadata belongs only to current candidates"
            );
            statuses
        }

        /// Poll only in the test to model subsequent ordinary manager passes.
        async fn ready(&mut self, pool: &sqlx::PgPool, keys: &[WarmKey], host: HostMachineId) {
            tokio::time::timeout(Duration::from_secs(10), async {
                loop {
                    if self.pass(pool, keys)[&host] == WarmStatus::Ready {
                        return;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("warmed candidate must become ready on a subsequent pass");
        }

        async fn finish(mut self) {
            self.warming.tasks.abort_all();
            while let Some(result) = self.warming.tasks.join_next().await {
                if let Err(error) = result {
                    assert!(error.is_cancelled(), "warming worker panicked");
                }
            }
            self.cancel.cancel();
            tokio::time::timeout(Duration::from_secs(10), async {
                while let Some(result) = self.tasks.join_next().await {
                    result.unwrap();
                }
            })
            .await
            .expect("cache and origin lifecycle shutdown");
        }
    }

    fn key(seed: u8, artifacts: Vec<NicFirmwareArtifact>) -> WarmKey {
        WarmKey {
            host: MachineId::new(
                MachineIdSource::ProductBoardChassisSerial,
                [seed; 32],
                MachineType::Host,
            )
            .try_into()
            .unwrap(),
            requested_at: Utc::now(),
            artifacts,
        }
    }

    /// A hash that exceeds one manager pass remains owned and its eventual
    /// success is consumed, rather than starting the same hash again each pass.
    #[crate::sqlx_test]
    async fn slow_verification_finishes_across_manager_passes(pool: sqlx::PgPool) {
        let mut fixture = Fixture::new(64);
        let candidate = key(41, vec![fixture.cached(b"slow verification")]);
        let keys = [candidate];
        let host = keys[0].host;
        let (mut verifying, resume) = fixture.cache.test_gates().verify.pause();
        fixture.pass(&pool, &keys);
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                tokio::select! {
                    result = &mut verifying => { result.unwrap(); break; }
                    _ = tokio::time::sleep(Duration::from_millis(10)) => { fixture.pass(&pool, &keys); }
                }
            }
        }).await.expect("physical verification starts");
        let task = fixture.warming.records[&host].task.as_ref().unwrap().id();
        // Hold the real physical verifier beyond the old all-plan five-second
        // bound. A second pass must keep that exact wrapper, not restart it.
        tokio::time::sleep(PREPARATION_TIMEOUT + Duration::from_secs(1)).await;
        assert!(matches!(
            fixture.pass(&pool, &keys)[&host],
            WarmStatus::Pending(_)
        ));
        assert_eq!(
            fixture.warming.records[&host].task.as_ref().unwrap().id(),
            task
        );
        resume.send(()).unwrap();
        fixture.ready(&pool, &keys, host).await;
        assert!(fixture.warming.records[&host].remaining.is_empty());
        assert!(fixture.warming.tasks.is_empty());
        assert_eq!(fixture.pass(&pool, &keys)[&host], WarmStatus::Ready);
        assert!(
            fixture.warming.tasks.is_empty(),
            "successful digests are not rehashed each pass"
        );
        fixture.pass(&pool, &[]);
        assert!(
            fixture.warming.records.is_empty(),
            "withdrawn or admitted candidates release metadata"
        );
        fixture.finish().await;
    }

    /// The cache allows 32 simultaneous readers. A larger rollout plan must
    /// release each verified reader before opening the next distinct image.
    #[crate::sqlx_test]
    async fn warming_more_than_thirty_two_images_releases_each_reader(pool: sqlx::PgPool) {
        let mut fixture = Fixture::new(4096);
        let images = (0_u8..33)
            .map(|index| fixture.cached(&[index; 8]))
            .collect();
        let keys = [key(42, images)];
        fixture.ready(&pool, &keys, keys[0].host).await;
        assert!(fixture.warming.records[&keys[0].host].remaining.is_empty());
        fixture.finish().await;
    }

    /// Two small images fit on disk but cannot refill under their own operation
    /// retention when each new download reserves the cache's entire capacity.
    #[crate::sqlx_test]
    async fn warmed_images_need_capacity_to_refill_after_eviction(pool: sqlx::PgPool) {
        let mut fixture = Fixture::new(64);
        let first = fixture.cached(&[1_u8; 8]);
        let second = fixture.cached(&[2_u8; 8]);
        // Repeated targets share one image; only distinct digests consume space.
        let keys = [key(46, vec![first.clone(), second.clone(), first.clone()])];
        let host = keys[0].host;
        let pending = WarmStatus::Pending(
            "increase firmware_global.nic_firmware_cache_capacity_bytes to allow refilling the selected firmware images",
        );
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let statuses = fixture.pass(&pool, &keys);
                assert_ne!(statuses[&host], WarmStatus::Ready);
                if fixture.warming.records[&host].remaining.is_empty() {
                    assert_eq!(statuses[&host], pending);
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("both images must finish verification without authorizing admission");
        assert_eq!(fixture.warming.records[&host].verified_sizes, vec![8, 8]);
        assert_eq!(fixture.pass(&pool, &keys)[&host], pending);
        assert!(
            fixture.warming.tasks.is_empty(),
            "capacity waits do not rehash"
        );

        let first_digest = first.sha256.parse::<ArtifactDigest>().unwrap();
        let second_digest = second.sha256.parse::<ArtifactDigest>().unwrap();
        let other_digest = hex::encode(Sha256::digest([3_u8; 8]))
            .parse::<ArtifactDigest>()
            .unwrap();
        // A competing reservation can evict an unadmitted selected image. Keep
        // the second image retained, as another operation sharing it would do.
        assert!(matches!(
            fixture
                .cache
                .open(
                    &first.url,
                    other_digest,
                    &HashSet::from([second_digest, other_digest]),
                )
                .await,
            Err(CacheError::Capacity)
        ));
        let directory = fixture.directory.path().join("digest-v1");
        assert!(!directory.join(&first.sha256).exists());
        assert!(directory.join(&second.sha256).exists());
        // Freezing both digests would now prevent Scout from refilling the
        // missing image: eight retained bytes plus a 64-byte reservation do not fit.
        assert!(matches!(
            fixture
                .cache
                .open(
                    &first.url,
                    first_digest,
                    &HashSet::from([first_digest, second_digest]),
                )
                .await,
            Err(CacheError::Capacity)
        ));
        fixture.finish().await;
    }

    /// Two unavailable origins cannot monopolize task slots. A later cached
    /// candidate completes, while failed downloads remain pending and can retry.
    #[crate::sqlx_test]
    async fn failed_warming_yields_slots_and_retries_after_origin_recovers(pool: sqlx::PgPool) {
        const IMAGE: &[u8] = b"idle NIC firmware";
        let mut fixture = Fixture::new(128);
        let failing = Arc::new(AtomicBool::new(true));
        let app = Router::new()
            .route(
                "/image",
                axum::routing::get(|State(failing): State<Arc<AtomicBool>>| async move {
                    if failing.load(Ordering::Relaxed) {
                        (StatusCode::BAD_GATEWAY, &b"origin unavailable"[..])
                    } else {
                        (StatusCode::OK, IMAGE)
                    }
                }),
            )
            .with_state(failing.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let cancel = fixture.cancel.clone();
        fixture.tasks.spawn(async move {
            axum::serve(listener, app)
                .with_graceful_shutdown(cancel.cancelled_owned())
                .await
                .unwrap();
        });
        let unavailable = NicFirmwareArtifact {
            url: format!("http://{address}/image").parse().unwrap(),
            sha256: hex::encode(Sha256::digest(IMAGE)),
        };
        let keys = [
            key(43, vec![unavailable.clone()]),
            key(44, vec![unavailable]),
            key(45, vec![fixture.cached(b"later host")]),
        ];
        fixture.ready(&pool, &keys, keys[2].host).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let statuses = fixture.pass(&pool, &keys);
                assert_ne!(statuses[&keys[0].host], WarmStatus::Ready);
                assert_ne!(statuses[&keys[1].host], WarmStatus::Ready);
                if [keys[0].host, keys[1].host].iter().any(|host| {
                    statuses[host]
                        == WarmStatus::Pending("waiting to retry a site firmware artifact download")
                }) {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("an actual origin failure must reach the pending diagnostic");
        failing.store(false, Ordering::Relaxed);
        fixture.ready(&pool, &keys, keys[0].host).await;
        fixture.ready(&pool, &keys, keys[1].host).await;
        fixture.finish().await;
    }
}
