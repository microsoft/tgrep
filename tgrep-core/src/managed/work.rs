// Copyright (c) Microsoft Corporation. All rights reserved.

use super::catalog::{next_revision, sql_integer, text, unsigned};
use super::lifetime::ActivityGuard;
use super::{CommitState, Error, ErrorCategory, Id, Namespace, OperationState, Result};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

const CONTROL_REFRESH: Duration = Duration::from_secs(1);

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Allocation {
    pub version: u64,
    pub coordinator: Option<Id>,
    pub storage_bytes: Option<u64>,
    pub staging_bytes: u64,
    pub private_work_bytes: u64,
    pub work_slots: u32,
}

impl Allocation {
    pub(crate) fn local(policy: &super::Policy) -> Self {
        Self {
            version: 1,
            coordinator: None,
            storage_bytes: None,
            staging_bytes: policy.work.staging_bytes,
            private_work_bytes: policy.work.private_work_bytes,
            work_slots: policy.work.workers,
        }
    }

    pub(crate) fn validate(&self) -> Result<()> {
        for value in [self.staging_bytes, self.private_work_bytes]
            .into_iter()
            .chain(self.storage_bytes)
        {
            if value == 0 || value > i64::MAX as u64 {
                return Err(Error::invalid(
                    "allocation byte values must be in 1..=i64::MAX",
                ));
            }
        }
        if !(1..=64).contains(&self.work_slots) {
            return Err(Error::invalid("allocation work_slots must be in 1..=64"));
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkRequest {
    pub allocation_version: u64,
    pub staging_bytes: u64,
    pub private_bytes: u64,
    pub slots: u32,
}

/// What a view operation stages from: the commit it builds and the worktree
/// input epoch it reconciles.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ViewInputs {
    pub(crate) commit: String,
    pub(crate) epoch: u64,
}

/// The largest staging reservation a view's work ran out of for one set of its
/// inputs. It is kept with the view, so other views and changed inputs never
/// inherit it.
#[derive(Default)]
pub(crate) struct ExhaustedStaging(Mutex<Option<(ViewInputs, u64)>>);

impl ExhaustedStaging {
    fn bytes(&self, inputs: &ViewInputs) -> u64 {
        match &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Some((exhausted, bytes)) if exhausted == inputs => *bytes,
            _ => 0,
        }
    }

    fn record(&self, inputs: &ViewInputs, bytes: u64) {
        let mut evidence = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let bytes = match &*evidence {
            Some((exhausted, previous)) if exhausted == inputs => bytes.max(*previous),
            _ => bytes,
        };
        *evidence = Some((inputs.clone(), bytes));
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

pub(crate) struct ViewStaging {
    pub(crate) exhausted: Arc<ExhaustedStaging>,
    pub(crate) inputs: ViewInputs,
}

/// Consecutive private-memory failures on unchanged inputs after which a
/// view's automatic reconciliation waits for more memory or new inputs.
pub(crate) const PARK_AFTER_FAILURES: u32 = 3;

/// Why a view's last refreshes ran out of their reserved private memory.
#[derive(Clone, Debug, Serialize)]
pub struct PrivateExhaustion {
    /// Consecutive failures on the view's current inputs.
    pub failures: u32,
    /// The largest private reservation those failures ran with.
    pub granted_private_bytes: u64,
    /// What a refresh admitted now would reserve.
    pub available_private_bytes: u64,
    /// Whether automatic reconciliation should wait: enough failures and no
    /// more memory than they already had. Never true for a ready view, whose
    /// verification keeps running while it serves.
    pub parked: bool,
    /// The last failure's detail.
    pub detail: String,
}

struct PrivateEvidence {
    inputs: ViewInputs,
    failures: u32,
    granted: u64,
    detail: String,
}

/// A view's private-memory failures for one set of its inputs. Like
/// [`ExhaustedStaging`], it is kept with the view and forgotten when the
/// inputs change or the view publishes.
#[derive(Default)]
pub(crate) struct ExhaustedPrivate(Mutex<Option<PrivateEvidence>>);

impl ExhaustedPrivate {
    pub(crate) fn record(&self, inputs: &ViewInputs, granted: u64, detail: &str) {
        let mut evidence = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let (failures, granted) = match &*evidence {
            Some(previous) if previous.inputs == *inputs => (
                previous.failures.saturating_add(1),
                granted.max(previous.granted),
            ),
            _ => (1, granted),
        };
        *evidence = Some(PrivateEvidence {
            inputs: inputs.clone(),
            failures,
            granted,
            detail: detail.into(),
        });
    }

    /// The failure count, largest grant and last detail for these inputs.
    pub(crate) fn matching(&self, inputs: &ViewInputs) -> Option<(u32, u64, String)> {
        match &*self.0.lock().unwrap_or_else(PoisonError::into_inner) {
            Some(evidence) if evidence.inputs == *inputs => {
                Some((evidence.failures, evidence.granted, evidence.detail.clone()))
            }
            _ => None,
        }
    }

    pub(crate) fn clear(&self) {
        *self.0.lock().unwrap_or_else(PoisonError::into_inner) = None;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReservationRecord {
    pub id: Id,
    pub instance: Id,
    pub operation: Id,
    pub owner: Option<Id>,
    pub request: WorkRequest,
    pub producer_ended: bool,
    pub error: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkUsage {
    pub reservations: u64,
    pub reserved_staging_bytes: u64,
    pub unconsumed_staging_bytes: u64,
    pub reserved_private_bytes: u64,
    pub reserved_slots: u64,
    pub object_logical_bytes: u64,
    pub catalog_file_bytes: u64,
    pub control_logical_bytes: u64,
    pub memory: super::MemoryUsage,
    pub storage: super::StorageUsage,
}

pub(crate) fn allocation_row(connection: &rusqlite::Connection) -> Result<Allocation> {
    let record: String = connection.query_row(
        "SELECT record FROM records WHERE kind='allocation' AND id='namespace'",
        [],
        |row| row.get(0),
    )?;
    let allocation: Allocation = serde_json::from_str(&record)?;
    allocation.validate()?;
    Ok(allocation)
}

pub(crate) fn ensure_admission(connection: &rusqlite::Connection) -> Result<()> {
    let state: String =
        connection.query_row("SELECT admission FROM state WHERE singleton=1", [], |row| {
            row.get(0)
        })?;
    if state != "open" {
        return Err(Error::busy(&format!("namespace-admission-{state}")));
    }
    Ok(())
}

/// Collection is what frees storage, so foreground work holding every shared
/// slot and all private work memory must not starve it: a long build would
/// otherwise keep pending deletions charged until it ends. One collection
/// pass runs in a fixed lane beyond the shared limits, so reservations never
/// exceed the shared limits plus this lane.
pub(crate) const COLLECTION_LANE_SLOTS: u64 = 1;
pub(crate) const COLLECTION_PRIVATE_BYTES: u64 = 2 * 1024 * 1024;

/// Slots and private bytes of collection reservations charged to the lane
/// instead of the shared limits.
pub(crate) fn maintenance_lane(connection: &rusqlite::Connection) -> Result<(u64, u64)> {
    let (slots, private) = connection.query_row(
        "SELECT coalesce(sum(r.slots),0),
                coalesce(sum(json_extract(r.record,'$.request.private_bytes')),0)
         FROM reservations r JOIN operations o ON o.id=r.operation_id
         WHERE json_extract(o.record,'$.kind')='collection'",
        [],
        |row| Ok((unsigned(row, 0)?, unsigned(row, 1)?)),
    )?;
    Ok((
        slots.min(COLLECTION_LANE_SLOTS),
        private.min(COLLECTION_PRIVATE_BYTES),
    ))
}

fn reserved_usage(
    connection: &rusqlite::Connection,
    metadata: u64,
    allocated: super::Measurement<u64>,
    memory: &mut super::memory::MemoryState,
) -> Result<WorkUsage> {
    let memory = memory.usage(connection)?;
    let counters = super::accounting::counters(connection)?;
    let storage = super::accounting::ledger(connection, &counters, metadata, allocated)?;
    Ok(WorkUsage {
        reservations: counters.get("reservations")?,
        reserved_staging_bytes: counters.get("reserved_staging")?,
        reserved_private_bytes: counters.get("reserved_private")?,
        reserved_slots: counters.get("reserved_slots")?,
        object_logical_bytes: counters.get("object_logical")?,
        catalog_file_bytes: metadata,
        unconsumed_staging_bytes: counters.get("unconsumed_staging")?,
        control_logical_bytes: counters.get("control_logical")?,
        memory,
        storage,
    })
}

/// Staging a view operation is expected to write: its namespace's largest
/// published generation plus checkpoint, doubled for build-stage spill. There
/// is no estimate before a generation is published.
fn view_staging_estimate(connection: &rusqlite::Connection) -> Result<Option<u64>> {
    let (generation, checkpoint): (Option<i64>, i64) = connection.query_row(
        "SELECT max(CASE WHEN kind='generation' THEN json_extract(record,'$.logical_bytes') END),
                coalesce(max(CASE WHEN kind='checkpoint' THEN json_extract(record,'$.logical_bytes') END),0)
         FROM objects WHERE state='published' AND kind IN ('generation','checkpoint')",
        [],
        |row| Ok((row.get(0)?, row.get(1)?)),
    )?;
    let Some(generation) = generation else {
        return Ok(None);
    };
    let bytes =
        |value: i64| u64::try_from(value).map_err(|_| Error::corrupt("negative object size"));
    Ok(bytes(generation)?
        .checked_add(bytes(checkpoint)?)
        .and_then(|total| total.checked_mul(2))
        .map(|total| total.max(1)))
}

impl Namespace {
    pub(crate) fn check_operation_lifetime(
        &self,
        operation: &super::OperationRecord,
    ) -> Result<()> {
        if operation.instance != *self.instance() {
            return Err(Error::new(
                ErrorCategory::StaleIdentity,
                "operation-instance-ended",
                "inspect or recover the prior instance's receipt",
            )
            .committed(operation.committed_state));
        }
        let now = self.clock.now()?;
        if now.boot != operation.accepted_at.boot || now.millis < operation.accepted_at.millis {
            return Err(Error::new(
                ErrorCategory::RecoveryRequired,
                "operation-clock-unknown",
                "operation lifetime cannot be proved",
            ));
        }
        if now.millis - operation.accepted_at.millis
            >= self.policy()?.policy.work.operation_timeout_ms
        {
            return Err(Error::new(
                ErrorCategory::Deadline,
                "operation-deadline",
                "operation exhausted its accepted lifetime",
            ));
        }
        Ok(())
    }

    pub fn allocation(&self) -> Result<Allocation> {
        self.read(allocation_row)
    }

    pub fn update_allocation(
        &self,
        expected: u64,
        mut allocation: Allocation,
    ) -> Result<Allocation> {
        allocation.validate()?;
        self.transaction(|transaction| {
            ensure_admission(transaction)?;
            let previous = allocation_row(transaction)?;
            if previous.version != expected {
                return Err(Error::stale_version(previous.version));
            }
            allocation.version = expected.checked_add(1)
                .filter(|value| *value <= i64::MAX as u64)
                .ok_or_else(|| Error::corrupt("allocation version exhausted"))?;
            transaction.execute(
                "UPDATE records SET version=?1,record=?2 WHERE kind='allocation' AND id='namespace'",
                params![sql_integer(allocation.version)?, text(&allocation)?],
            )?;
            next_revision(transaction)?;
            Ok(allocation)
        })
    }

    /// Catalog files are namespace-local; other repositories never consume this allocation.
    pub fn work_usage(&self) -> Result<WorkUsage> {
        let (metadata, allocated) = self.catalog_file_usage()?;
        let mut memory = self.memory.lock()?;
        self.read(|connection| reserved_usage(connection, metadata, allocated, &mut memory))
    }

    pub(crate) fn catalog_file_bytes(&self) -> Result<u64> {
        Ok(self.catalog_file_usage()?.0)
    }

    fn catalog_file_usage(&self) -> Result<(u64, super::Measurement<u64>)> {
        let mut total = 0_u64;
        let mut allocated = 0_u64;
        let mut unavailable = None;
        for name in [
            "namespace.json",
            "owner.lock",
            "activity.lock",
            "catalog.sqlite",
            "catalog.sqlite-wal",
            "catalog.sqlite-shm",
            "catalog.sqlite-journal",
        ] {
            match self.directory.observe_file(name) {
                Ok(file) => {
                    total = total
                        .checked_add(file.logical_bytes)
                        .ok_or_else(|| Error::corrupt("catalog size overflow"))?;
                    match file.allocated_bytes {
                        super::Measurement::Observed { value } => {
                            allocated = allocated
                                .checked_add(value)
                                .ok_or_else(|| Error::corrupt("catalog allocation overflow"))?;
                        }
                        super::Measurement::Unavailable { reason } => unavailable = Some(reason),
                    }
                }
                Err(error)
                    if name.starts_with("catalog.sqlite-")
                        && error.source_io_kind() == Some(std::io::ErrorKind::NotFound) => {}
                Err(error) => return Err(error),
            }
        }
        Ok((
            total,
            match unavailable {
                Some(reason) => super::Measurement::Unavailable { reason },
                None => super::Measurement::Observed { value: allocated },
            },
        ))
    }

    pub fn reserve(
        self: &Arc<Self>,
        operation: &Id,
        owner: Option<&Id>,
        request: WorkRequest,
    ) -> Result<Arc<WorkPermit>> {
        self.reserve_inner(operation, owner, request, None)
    }

    pub(crate) fn reserve_view(
        self: &Arc<Self>,
        operation: &Id,
        owner: Option<&Id>,
        allocation_version: u64,
        staging: ViewStaging,
    ) -> Result<Arc<WorkPermit>> {
        let versioned = self.policy()?;
        let policy = &versioned.policy;
        let allocation = self.allocation()?;
        self.reserve_inner(
            operation,
            owner,
            WorkRequest {
                allocation_version,
                slots: 1,
                staging_bytes: (policy.work.staging_bytes / u64::from(policy.work.workers))
                    .min(allocation.staging_bytes),
                private_bytes: view_private_request(policy, &allocation),
            },
            Some((versioned, staging)),
        )
    }

    /// The private bytes a view's work admitted now would reserve, or zero
    /// when retained memory and other reservations leave less than the
    /// minimum a view's work needs, which admission would refuse.
    pub(crate) fn view_private_grant(&self) -> Result<u64> {
        let policy = self.policy()?.policy;
        let allocation = self.allocation()?;
        let limit = policy
            .work
            .private_work_bytes
            .min(allocation.private_work_bytes);
        let mut memory = self.memory.lock()?;
        let room = match self.read(|connection| memory.unreserved_capacity(connection, limit)) {
            Ok(room) => room,
            Err(error) if error.category == ErrorCategory::ResourcePressure => 0,
            Err(error) => return Err(error),
        };
        let grant = view_private_request(&policy, &allocation).min(room);
        Ok(if grant < policy.work.minimum_private_bytes()? {
            0
        } else {
            grant
        })
    }

    fn reserve_inner(
        self: &Arc<Self>,
        operation: &Id,
        owner: Option<&Id>,
        request: WorkRequest,
        view: Option<(super::VersionedPolicy, ViewStaging)>,
    ) -> Result<Arc<WorkPermit>> {
        let admitted = Instant::now();
        let catalog_baseline = self.catalog_metrics.snapshot();
        let activity = ActivityGuard::acquire(&self.directory)?;
        let (view_policy, view_staging) = view.unzip();
        let private_minimum = view_policy
            .as_ref()
            .map(|versioned| versioned.policy.work.minimum_private_bytes())
            .transpose()?;
        let view = private_minimum.is_some();
        let versioned = match view_policy {
            Some(versioned) => versioned,
            None => self.policy()?,
        };
        let policy = &versioned.policy;
        let operation_record = self.operation(operation)?;
        let elapsed = self.operation_elapsed_ms(&operation_record)?;
        let remaining_ms = policy
            .work
            .operation_timeout_ms
            .checked_sub(elapsed)
            .filter(|remaining| *remaining != 0)
            .ok_or_else(|| {
                Error::new(
                    ErrorCategory::Deadline,
                    "operation-deadline",
                    "queue and execution time budget exhausted",
                )
            })?;
        let reclamation = operation_record.kind == "collection";
        if (!reclamation && request.staging_bytes == 0)
            || request.private_bytes == 0
            || request.slots == 0
        {
            return Err(Error::invalid(
                "reservations need positive byte and slot limits",
            ));
        }
        if operation_record.cancelled
            || (!reclamation && operation_record.committed_state != CommitState::NotCommitted)
            || !matches!(
                operation_record.state,
                OperationState::Accepted | OperationState::Preparing
            )
        {
            return Err(Error::busy("operation-is-not-admissible"));
        }
        if let Some(owner) = owner {
            self.validate_active_owner(owner)?;
        }
        let mut record = ReservationRecord {
            id: Id::new()?,
            instance: self.instance().clone(),
            operation: operation.clone(),
            owner: owner.cloned(),
            request,
            producer_ended: false,
            error: None,
        };
        let mut memory = self.memory.lock()?;
        let mut wal_reclaimed = false;
        loop {
            let admitted = self.transaction(|transaction| {
                ensure_admission(transaction)?;
                let current: u64 = transaction.query_row(
                    "SELECT policy_version FROM state WHERE singleton=1",
                    [],
                    |row| unsigned(row, 0),
                )?;
                if current != versioned.version {
                    return Err(Error::stale_version(current));
                }
                let allocation = allocation_row(transaction)?;
                if allocation.version != record.request.allocation_version {
                    return Err(Error::stale_version(allocation.version));
                }
                let already: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM reservations WHERE operation_id=?1)",
                    [operation.as_str()],
                    |row| row.get(0),
                )?;
                if already {
                    return Err(Error::busy("operation-already-reserved"));
                }
                // Sample catalog files under the writer lock: beginning the
                // transaction may have checkpointed and truncated the WAL.
                let (metadata, allocated) = self.catalog_file_usage()?;
                let usage = reserved_usage(transaction, metadata, allocated, &mut memory)?;
                let private = usage
                    .reserved_private_bytes
                    .checked_add(usage.memory.unreserved_retained_private_estimate_bytes)
                    .ok_or_else(|| Error::pressure("private-account-overflow"))?;
                // Collection is admitted against the shared limits plus its
                // lane; other work only against what the lane does not cover.
                let (used_slots, private, lane_slots, lane_private) = if reclamation {
                    (
                        usage.reserved_slots,
                        private,
                        COLLECTION_LANE_SLOTS,
                        COLLECTION_PRIVATE_BYTES,
                    )
                } else {
                    let (slots, bytes) = maintenance_lane(transaction)?;
                    let shared = usage
                        .reserved_slots
                        .checked_sub(slots)
                        .zip(private.checked_sub(bytes))
                        .ok_or_else(|| {
                            Error::corrupt("reservation counters are below their collection lane")
                        })?;
                    (shared.0, shared.1, 0, 0)
                };
                if let Some(minimum) = private_minimum {
                    let remaining = allocation
                        .private_work_bytes
                        .min(policy.work.private_work_bytes)
                        .saturating_sub(private);
                    record.request.private_bytes = record.request.private_bytes.min(remaining);
                    if record.request.private_bytes < minimum {
                        return Err(Error::pressure("private-work-allocation"));
                    }
                }
                let staging_limit = allocation.staging_bytes.min(policy.work.staging_bytes);
                if view {
                    // The policy's staging is a ceiling, not a need: a view may
                    // instead take the smaller of the remaining staging quota and
                    // storage headroom when that still covers its estimate and
                    // more than this view's work already ran out of for the same
                    // inputs. Storage is fitted only once a WAL checkpoint could
                    // reclaim catalog bytes.
                    let mut room = staging_limit.saturating_sub(usage.reserved_staging_bytes);
                    let mut shortage = "staging-allocation";
                    if let Some(limit) = allocation.storage_bytes {
                        let headroom =
                            limit.saturating_sub(usage.storage.charged_overlap_logical_bytes);
                        if headroom < room {
                            room = headroom;
                            shortage = "namespace-storage-allocation";
                        }
                    }
                    if room < record.request.staging_bytes {
                        let exhausted = view_staging
                            .as_ref()
                            .map_or(0, |staging| staging.exhausted.bytes(&staging.inputs));
                        let estimate =
                            if shortage == "namespace-storage-allocation" && !wal_reclaimed {
                                None
                            } else {
                                view_staging_estimate(transaction)?
                            };
                        match estimate {
                            Some(estimate) if room >= estimate && room > exhausted => {
                                record.request.staging_bytes = room;
                            }
                            _ => return Err(Error::pressure(shortage)),
                        }
                    }
                }
                for (used, wanted, limit, reason) in [
                    (
                        usage.reserved_staging_bytes,
                        record.request.staging_bytes,
                        staging_limit,
                        "staging-allocation",
                    ),
                    (
                        private,
                        record.request.private_bytes,
                        allocation
                            .private_work_bytes
                            .min(policy.work.private_work_bytes)
                            .saturating_add(lane_private),
                        "private-work-allocation",
                    ),
                    (
                        used_slots,
                        u64::from(record.request.slots),
                        u64::from(allocation.work_slots.min(policy.work.workers))
                            .saturating_add(lane_slots),
                        "work-slot-allocation",
                    ),
                ] {
                    if used.checked_add(wanted).is_none_or(|total| total > limit) {
                        return Err(Error::pressure(reason));
                    }
                }
                if let Some(limit) = allocation.storage_bytes.filter(|_| !reclamation) {
                    let wanted = usage
                        .storage
                        .charged_overlap_logical_bytes
                        .checked_add(record.request.staging_bytes);
                    if wanted.is_none_or(|value| value > limit) {
                        return Err(Error::pressure("namespace-storage-allocation"));
                    }
                }
                transaction.execute(
                    "INSERT INTO reservations VALUES(?1,?2,?3,?4,?5,?6)",
                    params![
                        record.id.as_str(),
                        operation.as_str(),
                        owner.map(Id::as_str),
                        sql_integer(record.request.staging_bytes)?,
                        record.request.slots,
                        text(&record)?
                    ],
                )?;
                Ok(())
            });
            match admitted {
                // Charged catalog bytes include WAL frames that a checkpoint
                // reclaims; refusing on them would hold admission closed until
                // unrelated writes happen to cross the checkpoint threshold.
                Err(error)
                    if error.reason_code == "namespace-storage-allocation" && !wal_reclaimed =>
                {
                    wal_reclaimed = true;
                    // Views retry even without reclaimed frames: the retry may
                    // fit a smaller staging reservation.
                    if !self.truncate_catalog_wal()? && !view {
                        return Err(error);
                    }
                }
                admitted => break admitted?,
            }
        }
        let deadline = Instant::now()
            .checked_add(Duration::from_millis(remaining_ms))
            .ok_or_else(|| Error::invalid("operation deadline overflow"))?;
        Ok(Arc::new(WorkPermit {
            namespace: Arc::clone(self),
            record,
            bytes_written: AtomicU64::new(0),
            private_bytes: AtomicU64::new(0),
            retained_private_bytes: AtomicU64::new(0),
            peak_private_bytes: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            inventory_failed: AtomicBool::new(false),
            finished: AtomicBool::new(false),
            deadline,
            admitted,
            catalog_baseline,
            queue_us: elapsed.saturating_mul(1000),
            control_us: AtomicU64::new(micros(admitted.elapsed())),
            control_checks: AtomicU64::new(0),
            next_check_us: AtomicU64::new(0),
            next_refresh_us: AtomicU64::new(0),
            control_revision: AtomicU64::new(0),
            control: Mutex::new(()),
            read_limits: ReadLimits {
                policy_version: versioned.version,
                blob_bytes: policy.work.blob_bytes,
                sort_buffer_bytes: policy.work.sort_buffer_bytes,
            },
            worker_wait_us: AtomicU64::new(0),
            parent_wait_us: AtomicU64::new(0),
            parent_handles: AtomicU64::new(0),
            peak_parent_handles: AtomicU64::new(0),
            read_wait_us: AtomicU64::new(0),
            peak_read_bytes: AtomicU64::new(0),
            read_bytes: AtomicU64::new(0),
            peak_workers: AtomicU64::new(0),
            view_staging,
            _activity: activity,
        }))
    }

    pub fn validate_active_owner(&self, id: &Id) -> Result<()> {
        let record = self.inspect_owner(id)?;
        if record.claim.instance != *self.instance() || record.released || !record.registered {
            return Err(Error::new(
                ErrorCategory::StaleIdentity,
                "inactive-owner",
                "owner is not active in this daemon",
            ));
        }
        match record.last_proof {
            super::OwnerProof::Held => Ok(()),
            super::OwnerProof::Ended => Err(Error::new(
                ErrorCategory::StaleIdentity,
                "owner-ended",
                "owner lifetime has ended",
            )),
            super::OwnerProof::Unknown => Err(Error::busy("owner-proof-unknown")),
        }
    }

    pub fn acknowledge_operations(&self, scope: &Id, through: u64) -> Result<u64> {
        let readers = self
            .operation_readers
            .lock()
            .map_err(|_| Error::corrupt("operation reader registry poisoned"))?;
        self.transaction(|transaction| {
            let floor: u64 = transaction.query_row("SELECT floor FROM scopes WHERE id=?1",
                [scope.as_str()], |row| unsigned(row, 0))?;
            if through <= floor { return Ok(floor); }
            for id in readers.keys() {
                let protected: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM operations WHERE id=?1 AND scope=?2 AND sequence<=?3)",
                    params![id.as_str(),scope.as_str(),sql_integer(through)?], |row| row.get(0),
                )?;
                if protected { return Err(Error::busy("operation-result-still-in-use")); }
            }
            let pending: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM operations WHERE scope=?1 AND sequence<=?2 AND state NOT IN ('completed','cancelled','failed'))",
                params![scope.as_str(), sql_integer(through)?], |row| row.get(0),
            )?;
            if pending { return Err(Error::busy("uncompleted-operation-before-watermark")); }
            let referenced: bool = transaction.query_row(
                &format!(
                    "SELECT EXISTS(SELECT 1 FROM operations WHERE scope=?1 AND sequence<=?2 AND {})",
                    super::management::referenced_operation()
                ),
                params![scope.as_str(),sql_integer(through)?], |row| row.get(0),
            )?;
            if referenced { return Err(Error::busy("operation-still-protects-preparation")); }
            transaction.execute("DELETE FROM operations WHERE scope=?1 AND sequence<=?2",
                params![scope.as_str(), sql_integer(through)?])?;
            transaction.execute("UPDATE scopes SET floor=?2 WHERE id=?1",
                params![scope.as_str(), sql_integer(through)?])?;
            Ok(through)
        })
    }

    pub(crate) fn record_operation_result(
        &self,
        id: &Id,
        result: std::result::Result<serde_json::Value, Error>,
        committed: bool,
    ) -> Result<()> {
        self.transaction(|transaction| {
            let record: String = transaction.query_row(
                "SELECT record FROM operations WHERE id=?1",
                [id.as_str()],
                |row| row.get(0),
            )?;
            let mut operation: super::OperationRecord = serde_json::from_str(&record)?;
            // The first terminal outcome wins: recovery may have resolved a
            // cancelled or expired receipt while its worker was finishing.
            // An error may still follow a completed receipt's result, which
            // reports a failure after the commit.
            if matches!(
                operation.state,
                OperationState::Failed | OperationState::Cancelled
            ) || (result.is_ok() && operation.state == OperationState::Completed)
            {
                return Ok(());
            }
            match result {
                Ok(result) => {
                    operation.state = OperationState::Completed;
                    operation.result = Some(result);
                    if committed {
                        operation.committed_state = CommitState::Committed;
                    }
                }
                Err(mut error) => {
                    operation.state = if operation.state == OperationState::Completed {
                        OperationState::Completed
                    } else if error.category == ErrorCategory::Cancelled {
                        OperationState::Cancelled
                    } else {
                        OperationState::Failed
                    };
                    // A builder's publication is not the parent view's commit.
                    // This fresh transaction reads the authoritative operation receipt.
                    error.committed_state = operation.committed_state;
                    error.operation_id = Some(id.to_string());
                    operation.error = Some(serde_json::to_value(error)?);
                }
            }
            Self::save_operation(transaction, &operation)
        })
    }

    /// Time since durable acceptance, using the same clock as work admission.
    pub fn operation_elapsed_ms(&self, operation: &super::OperationRecord) -> Result<u64> {
        if operation.instance != *self.instance() {
            return Err(Error::new(
                ErrorCategory::StaleIdentity,
                "operation-instance-ended",
                "old-instance operations require inspection or recovery, not execution",
            )
            .committed(operation.committed_state));
        }
        let now = self.clock.now()?;
        if now.boot != operation.accepted_at.boot || now.millis < operation.accepted_at.millis {
            return Err(Error::new(
                ErrorCategory::RecoveryRequired,
                "operation-clock-unknown",
                "operation lifetime needs restart recovery",
            ));
        }
        Ok(now.millis - operation.accepted_at.millis)
    }

    pub fn fail_operation(&self, id: &Id, mut error: Error) -> Result<super::OperationRecord> {
        self.transaction(|transaction| {
            let record: String = transaction.query_row(
                "SELECT record FROM operations WHERE id=?1",
                [id.as_str()],
                |row| row.get(0),
            )?;
            let mut operation: super::OperationRecord = serde_json::from_str(&record)?;
            if matches!(
                operation.state,
                OperationState::Failed | OperationState::Cancelled
            ) {
                return Ok(operation);
            }
            error.committed_state = operation.committed_state;
            error.operation_id = Some(id.to_string());
            operation.state = if operation.state == OperationState::Completed {
                OperationState::Completed
            } else if error.category == ErrorCategory::Cancelled {
                OperationState::Cancelled
            } else {
                OperationState::Failed
            };
            operation.committed_state = error.committed_state;
            operation.error = Some(serde_json::to_value(error)?);
            Self::save_operation(transaction, &operation)?;
            Ok(operation)
        })
    }

    pub(crate) fn operation_error(&self, id: &Id, mut error: Error) -> Error {
        match self.operation(id) {
            Ok(record) => error.committed_state = record.committed_state,
            Err(receipt) => {
                error.committed_state = CommitState::Unknown;
                error.detail = format!(
                    "{}; authoritative receipt unavailable: {receipt}",
                    error.detail
                );
            }
        }
        error.operation_id = Some(id.to_string());
        error
    }

    pub(crate) fn defer_operation(&self, id: &Id, reason: &str) -> Result<()> {
        let now = self.clock.now()?;
        let timeout = self.policy()?.policy.work.operation_timeout_ms;
        self.transaction(|transaction| {
            let record: String = transaction.query_row(
                "SELECT record FROM operations WHERE id=?1",
                [id.as_str()],
                |row| row.get(0),
            )?;
            let mut operation: super::OperationRecord = serde_json::from_str(&record)?;
            if operation.cancelled {
                return Err(Error::new(
                    ErrorCategory::Cancelled,
                    "operation-cancelled",
                    "deferred work was cancelled",
                ));
            }
            if operation.committed_state != CommitState::NotCommitted {
                return Err(Error::busy("operation-already-committed"));
            }
            let executing: bool = transaction.query_row(
                "SELECT EXISTS(SELECT 1 FROM reservations WHERE operation_id=?1)",
                [id.as_str()],
                |row| row.get(0),
            )?;
            if executing {
                return Ok(());
            }
            if now.boot != operation.accepted_at.boot
                || now.millis < operation.accepted_at.millis
                || now.millis - operation.accepted_at.millis >= timeout
            {
                return Err(Error::new(
                    ErrorCategory::Deadline,
                    "operation-deadline",
                    "deferred operation lifetime exhausted",
                ));
            }
            operation.state = OperationState::Accepted;
            operation.progress["waiting_reason"] = serde_json::json!(reason);
            Self::save_operation(transaction, &operation)
        })
    }
}

/// A reservation stays durable until every producer has stopped using it.
pub struct WorkPermit {
    pub(crate) namespace: Arc<Namespace>,
    pub(crate) record: ReservationRecord,
    bytes_written: AtomicU64,
    private_bytes: AtomicU64,
    retained_private_bytes: AtomicU64,
    peak_private_bytes: AtomicU64,
    cancelled: AtomicBool,
    inventory_failed: AtomicBool,
    finished: AtomicBool,
    deadline: Instant,
    admitted: Instant,
    catalog_baseline: (u64, u64),
    queue_us: u64,
    control_us: AtomicU64,
    control_checks: AtomicU64,
    next_check_us: AtomicU64,
    next_refresh_us: AtomicU64,
    control_revision: AtomicU64,
    control: Mutex<()>,
    read_limits: ReadLimits,
    worker_wait_us: AtomicU64,
    parent_wait_us: AtomicU64,
    parent_handles: AtomicU64,
    peak_parent_handles: AtomicU64,
    read_wait_us: AtomicU64,
    peak_read_bytes: AtomicU64,
    read_bytes: AtomicU64,
    peak_workers: AtomicU64,
    view_staging: Option<ViewStaging>,
    _activity: ActivityGuard,
}

#[derive(Clone, Copy)]
pub(crate) struct ReadLimits {
    pub(crate) policy_version: u64,
    pub(crate) blob_bytes: u64,
    pub(crate) sort_buffer_bytes: u64,
}

pub(crate) fn micros(duration: Duration) -> u64 {
    duration.as_micros().min(u128::from(u64::MAX)) as u64
}

/// A view's share of the policy's private work memory, within the allocation.
fn view_private_request(policy: &super::Policy, allocation: &Allocation) -> u64 {
    (policy.work.private_work_bytes / u64::from(policy.work.workers))
        .min(allocation.private_work_bytes)
}

fn private_exhausted(
    requested: u64,
    used: u64,
    limit: u64,
    caller: &std::panic::Location<'_>,
) -> Error {
    Error::new(
        ErrorCategory::ResourcePressure,
        "reserved-private-memory-exhausted",
        format!(
            "requested {requested} bytes at {}:{} with {used} of {limit} reserved private bytes in use",
            caller.file(),
            caller.line()
        ),
    )
}

#[derive(Default)]
pub(crate) struct CatalogMetrics {
    calls: AtomicU64,
    micros: AtomicU64,
}

impl CatalogMetrics {
    fn snapshot(&self) -> (u64, u64) {
        (
            self.calls.load(Ordering::Relaxed),
            self.micros.load(Ordering::Relaxed),
        )
    }

    pub(crate) fn start(&self) -> CatalogTimer<'_> {
        CatalogTimer {
            metrics: self,
            start: Instant::now(),
        }
    }
}

pub(crate) struct CatalogTimer<'a> {
    metrics: &'a CatalogMetrics,
    start: Instant,
}

impl Drop for CatalogTimer<'_> {
    fn drop(&mut self) {
        self.metrics
            .micros
            .fetch_add(micros(self.start.elapsed()), Ordering::Relaxed);
        self.metrics.calls.fetch_add(1, Ordering::Relaxed);
    }
}

/// Namespace job slots remain operation reservations. Discovery and verification
/// additionally share CPU, parent-handle and byte gates, never separate pools.
pub(crate) struct ReconciliationResources {
    workers: usize,
    state: Mutex<ReconciliationUsage>,
    ready: Condvar,
}

// Windows charges every component of a retained parent chain, so a 256 gate
// splits deep checkouts into ranges of a few parents and serializes
// verification. Kernel handles are not a scarce per-process descriptor table
// there; Unix keeps the conservative bound for RLIMIT_NOFILE.
#[cfg(windows)]
pub(crate) const RECONCILE_PARENT_HANDLES: u64 = 8192;
#[cfg(not(windows))]
pub(crate) const RECONCILE_PARENT_HANDLES: u64 = 256;

#[derive(Default)]
struct ReconciliationUsage {
    workers: usize,
    parent_handles: u64,
    read_bytes: u64,
}

impl Default for ReconciliationResources {
    fn default() -> Self {
        Self {
            workers: std::thread::available_parallelism()
                .map_or(1, usize::from)
                .min(64),
            state: Mutex::new(ReconciliationUsage::default()),
            ready: Condvar::new(),
        }
    }
}

pub(crate) struct Parallelism<'a> {
    resources: &'a ReconciliationResources,
    pub(crate) workers: usize,
}

impl Drop for Parallelism<'_> {
    fn drop(&mut self) {
        let mut state = self
            .resources
            .state
            .lock()
            .expect("reconciliation resource lock");
        state.workers -= self.workers;
        self.resources.ready.notify_all();
    }
}

pub(crate) struct ParentAdmission<'a> {
    permit: &'a WorkPermit,
    handles: u64,
    charged: u64,
}

impl Drop for ParentAdmission<'_> {
    fn drop(&mut self) {
        let resources = &self.permit.namespace.reconciliation;
        let mut state = resources
            .state
            .lock()
            .expect("reconciliation resource lock");
        state.parent_handles -= self.charged;
        self.permit
            .parent_handles
            .fetch_sub(self.handles, Ordering::Relaxed);
        resources.ready.notify_all();
    }
}

pub(crate) struct ReadAdmission<'a> {
    permit: &'a WorkPermit,
    charged: u64,
    bytes: u64,
    memory: MemoryCharge,
}

impl Drop for ReadAdmission<'_> {
    fn drop(&mut self) {
        let resources = &self.permit.namespace.reconciliation;
        let mut state = resources
            .state
            .lock()
            .expect("reconciliation resource lock");
        self.memory.resize(0).expect("releasing a memory charge");
        state.read_bytes -= self.charged;
        self.permit
            .read_bytes
            .fetch_sub(self.bytes, Ordering::Relaxed);
        resources.ready.notify_all();
    }
}

impl WorkPermit {
    pub(crate) fn read_limits(&self) -> ReadLimits {
        self.read_limits
    }

    pub(crate) fn parallelism(&self, wanted: usize) -> Result<Parallelism<'_>> {
        let start = Instant::now();
        let resources = &self.namespace.reconciliation;
        loop {
            self.check()?;
            let mut state = resources
                .state
                .lock()
                .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?;
            let workers = wanted
                .max(1)
                .min(resources.workers.saturating_sub(state.workers));
            if workers != 0 {
                state.workers += workers;
                self.peak_workers
                    .fetch_max(workers as u64, Ordering::Relaxed);
                self.worker_wait_us
                    .fetch_add(micros(start.elapsed()), Ordering::Relaxed);
                return Ok(Parallelism { resources, workers });
            }
            drop(
                resources
                    .ready
                    .wait_timeout(state, Duration::from_millis(10))
                    .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?,
            );
        }
    }

    pub(crate) fn admit_parents(&self, handles: u64) -> Result<ParentAdmission<'_>> {
        let start = Instant::now();
        let resources = &self.namespace.reconciliation;
        // An unusually deep Windows parent runs alone, like oversized reads.
        // Unix retains just its last ancestor descriptor, regardless of depth.
        let charged = handles.min(RECONCILE_PARENT_HANDLES);
        loop {
            self.check()?;
            let mut state = resources
                .state
                .lock()
                .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?;
            if state.parent_handles <= RECONCILE_PARENT_HANDLES - charged {
                state.parent_handles += charged;
                let used = self.parent_handles.fetch_add(handles, Ordering::Relaxed) + handles;
                self.peak_parent_handles.fetch_max(used, Ordering::Relaxed);
                self.parent_wait_us
                    .fetch_add(micros(start.elapsed()), Ordering::Relaxed);
                return Ok(ParentAdmission {
                    permit: self,
                    handles,
                    charged,
                });
            }
            drop(
                resources
                    .ready
                    .wait_timeout(state, Duration::from_millis(10))
                    .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?,
            );
        }
    }

    pub(crate) fn admit_read(self: &Arc<Self>, bytes: u64) -> Result<ReadAdmission<'_>> {
        let start = Instant::now();
        let resources = &self.namespace.reconciliation;
        // As in the normal builder, one oversized input runs alone. Its actual
        // buffers still have to fit the operation's private memory reservation.
        let charged = bytes.min(crate::builder::INDEX_BUILD_BATCH_BYTES);
        loop {
            self.check()?;
            let mut state = resources
                .state
                .lock()
                .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?;
            if state.read_bytes <= crate::builder::INDEX_BUILD_BATCH_BYTES - charged {
                // Already admitted reads can release private capacity. Never
                // wait for retained evidence/postings, which cannot drain here.
                match self.try_memory(bytes) {
                    Ok(memory) => {
                        state.read_bytes += charged;
                        let used = self.read_bytes.fetch_add(bytes, Ordering::Relaxed) + bytes;
                        self.peak_read_bytes.fetch_max(used, Ordering::Relaxed);
                        self.read_wait_us
                            .fetch_add(micros(start.elapsed()), Ordering::Relaxed);
                        return Ok(ReadAdmission {
                            permit: self,
                            charged,
                            bytes,
                            memory,
                        });
                    }
                    Err(error)
                        if error.reason_code == "reserved-private-memory-exhausted"
                            && self.read_bytes.load(Ordering::Relaxed) != 0 => {}
                    Err(error) => return Err(error),
                }
            }
            drop(
                resources
                    .ready
                    .wait_timeout(state, Duration::from_millis(10))
                    .map_err(|_| Error::corrupt("reconciliation resource lock poisoned"))?,
            );
        }
    }

    pub(crate) fn observe_reconciliation(&self, stats: &mut crate::worktrees::ReconcileStats) {
        let catalog = self.namespace.catalog_metrics.snapshot();
        stats.namespace_catalog_calls = catalog.0.saturating_sub(self.catalog_baseline.0);
        stats.timings.namespace_catalog_us = catalog.1.saturating_sub(self.catalog_baseline.1);
        stats.timings.queue_us = self.queue_us;
        stats.timings.catalog_control_us = self.control_us.load(Ordering::Relaxed);
        stats.timings.worker_wait_us = self.worker_wait_us.load(Ordering::Relaxed);
        stats.timings.parent_wait_us = self.parent_wait_us.load(Ordering::Relaxed);
        stats.timings.read_wait_us = self.read_wait_us.load(Ordering::Relaxed);
        stats.timings.admitted_us = micros(self.admitted.elapsed());
        stats.control_checks = self.control_checks.load(Ordering::Relaxed);
        stats.peak_read_bytes = self.peak_read_bytes.load(Ordering::Relaxed);
        stats.peak_workers = self.peak_workers.load(Ordering::Relaxed);
        stats.peak_parent_handles = self.peak_parent_handles.load(Ordering::Relaxed);
        stats.peak_private_bytes = self.peak_private_bytes();
    }

    pub(crate) fn deadline(&self) -> Instant {
        self.deadline
    }
    pub fn operation_id(&self) -> &Id {
        &self.record.operation
    }
    pub fn staging_limit(&self) -> u64 {
        self.record.request.staging_bytes
    }
    pub fn private_limit(&self) -> u64 {
        self.record.request.private_bytes
    }
    /// The view inputs this permit stages from, when it is a view's work.
    pub(crate) fn view_inputs(&self) -> Option<&ViewInputs> {
        self.view_staging.as_ref().map(|staging| &staging.inputs)
    }
    pub fn bytes_written(&self) -> u64 {
        self.bytes_written.load(Ordering::Relaxed)
    }
    pub fn peak_private_bytes(&self) -> u64 {
        self.peak_private_bytes.load(Ordering::Relaxed)
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    pub(crate) fn retain_charge(&self, bytes: u64) {
        self.retained_private_bytes
            .fetch_add(bytes, Ordering::AcqRel);
    }

    pub(crate) fn release_retained_charge(&self, bytes: u64) {
        self.retained_private_bytes
            .fetch_sub(bytes, Ordering::AcqRel);
        self.private_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    pub fn check(&self) -> Result<()> {
        self.check_control(false)
    }

    pub(crate) fn check_now(&self) -> Result<()> {
        self.check_control(true)
    }

    fn check_control(&self, refresh: bool) -> Result<()> {
        self.check_local()?;
        if !refresh && self.control_is_fresh() {
            return Ok(());
        }
        let start = Instant::now();
        let _control = self
            .control
            .lock()
            .map_err(|_| Error::corrupt("work control lock poisoned"))?;
        if !refresh && self.control_is_fresh() {
            return self.check_local();
        }
        let result = (|| {
            if let Some(owner) = &self.record.owner {
                self.namespace.validate_active_owner(owner)?;
            }
            self.namespace.read(|connection| {
                self.check_versions(connection)?;
                Ok(self.namespace.work_revision.load(Ordering::Acquire))
            })
        })();
        self.control_us
            .fetch_add(micros(start.elapsed()), Ordering::Relaxed);
        self.control_checks.fetch_add(1, Ordering::Relaxed);
        if let Ok(revision) = &result {
            let elapsed = micros(self.admitted.elapsed());
            self.control_revision.store(*revision, Ordering::Release);
            self.next_check_us
                .store(elapsed.saturating_add(10_000), Ordering::Release);
            self.next_refresh_us.store(
                elapsed.saturating_add(micros(CONTROL_REFRESH)),
                Ordering::Release,
            );
        }
        result?;
        self.check_local()
    }

    fn control_is_fresh(&self) -> bool {
        let elapsed = micros(self.admitted.elapsed());
        if elapsed >= self.next_refresh_us.load(Ordering::Acquire) {
            return false;
        }
        let revision = self.namespace.work_revision.load(Ordering::Acquire);
        (revision != u64::MAX && revision == self.control_revision.load(Ordering::Acquire))
            || elapsed < self.next_check_us.load(Ordering::Acquire)
    }

    fn check_local(&self) -> Result<()> {
        if self.cancelled.load(Ordering::Acquire) {
            return Err(Error::new(
                ErrorCategory::Cancelled,
                "operation-cancelled",
                "work was cancelled",
            ));
        }
        if self.finished.load(Ordering::Acquire) {
            return Err(Error::busy("reservation-released"));
        }
        if Instant::now() >= self.deadline {
            return Err(Error::new(
                ErrorCategory::Deadline,
                "operation-deadline",
                "operation time budget exhausted",
            ));
        }
        Ok(())
    }

    pub(crate) fn check_versions(&self, connection: &rusqlite::Connection) -> Result<()> {
        self.check_local()?;
        let (policy, allocation, cancelled): (u64, u64, bool) = connection.query_row(
            "SELECT s.policy_version,a.version,json_extract(o.record,'$.cancelled')
             FROM state s,records a,operations o
             WHERE s.singleton=1 AND a.kind='allocation' AND a.id='namespace' AND o.id=?1",
            [self.record.operation.as_str()],
            |row| Ok((unsigned(row, 0)?, unsigned(row, 1)?, row.get(2)?)),
        )?;
        if cancelled {
            self.cancel();
            return Err(Error::new(
                ErrorCategory::Cancelled,
                "operation-cancelled",
                "work was cancelled",
            ));
        }
        if policy != self.read_limits.policy_version
            || allocation != self.record.request.allocation_version
        {
            self.cancel();
            return Err(Error::stale_version(
                if policy != self.read_limits.policy_version {
                    policy
                } else {
                    allocation
                },
            ));
        }
        Ok(())
    }

    pub(crate) fn charge_write(&self, amount: u64) -> Result<()> {
        self.check()?;
        #[allow(deprecated, reason = "Rust 1.88 compatibility")]
        self.bytes_written
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(amount)
                    .filter(|total| *total <= self.staging_limit())
            })
            .map_err(|_| {
                // A smaller reservation cannot succeed where this one ran out
                // for the same view inputs.
                if let Some(staging) = &self.view_staging {
                    staging
                        .exhausted
                        .record(&staging.inputs, self.staging_limit());
                }
                Error::pressure("reserved-staging-exhausted")
            })?;
        Ok(())
    }

    pub(crate) fn write(&self, file: &mut std::fs::File, bytes: &[u8]) -> std::io::Result<usize> {
        self.charge_write(bytes.len() as u64)
            .map_err(std::io::Error::other)?;
        let result = file.write(bytes);
        let written = result.as_ref().copied().unwrap_or(0);
        self.bytes_written
            .fetch_sub((bytes.len() - written) as u64, Ordering::AcqRel);
        result
    }

    #[track_caller]
    pub(crate) fn memory(self: &Arc<Self>, bytes: u64) -> Result<MemoryCharge> {
        self.check()?;
        self.try_memory(bytes)
    }

    #[track_caller]
    fn try_memory(self: &Arc<Self>, bytes: u64) -> Result<MemoryCharge> {
        let caller = std::panic::Location::caller();
        let limit = self.private_limit();
        #[allow(deprecated, reason = "Rust 1.88 compatibility")]
        let before = self
            .private_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|total| *total <= limit)
            })
            .map_err(|used| private_exhausted(bytes, used, limit, caller))?;
        self.peak_private_bytes
            .fetch_max(before + bytes, Ordering::Relaxed);
        Ok(MemoryCharge {
            permit: Arc::clone(self),
            bytes,
        })
    }

    pub(crate) fn finish(&self) -> Result<()> {
        let mut memory = self.namespace.memory.lock()?;
        if self.inventory_failed.load(Ordering::Acquire) {
            return Err(Error::new(
                ErrorCategory::RecoveryRequired,
                "write-inventory-incomplete",
                "reservation is retained until failed producer inventory is recovered",
            ));
        }
        if self.private_bytes.load(Ordering::Acquire)
            != self.retained_private_bytes.load(Ordering::Acquire)
        {
            return Err(Error::busy("reserved-producers-still-running"));
        }
        let result = self.namespace.transaction(|transaction| {
            let record: Option<String> = transaction
                .query_row(
                    "SELECT record FROM reservations WHERE id=?1",
                    [self.record.id.as_str()],
                    |row| row.get(0),
                )
                .optional()?;
            if let Some(record) = record {
                let record: ReservationRecord = serde_json::from_str(&record)?;
                if record.instance != *self.namespace.instance() {
                    return Err(Error::new(
                        ErrorCategory::StaleIdentity,
                        "reservation-instance",
                        "reservation belongs to another instance",
                    ));
                }
                transaction.execute(
                    "DELETE FROM reservations WHERE id=?1",
                    [self.record.id.as_str()],
                )?;
            }
            Ok(())
        });
        memory.finish_reservation(&self.record.id);
        result?;
        self.finished.store(true, Ordering::Release);
        Ok(())
    }
}

impl Drop for WorkPermit {
    fn drop(&mut self) {
        if !self.finished.load(Ordering::Acquire)
            && let Err(error) = self.finish()
        {
            crate::diagnostic!(
                "managed reservation {} remains for recovery: {error}",
                self.record.id
            );
            // Every producer owns this permit. Its destructor is an
            // authoritative end-of-work transition, not a lease timeout.
            if let Err(recording) = self.namespace.transaction(|transaction| {
                let encoded: Option<String> = transaction
                    .query_row(
                        "SELECT record FROM reservations WHERE id=?1",
                        [self.record.id.as_str()],
                        |row| row.get(0),
                    )
                    .optional()?;
                if let Some(encoded) = encoded {
                    let mut record: ReservationRecord = serde_json::from_str(&encoded)?;
                    if record.instance != self.record.instance
                        || record.operation != self.record.operation
                    {
                        return Err(Error::corrupt("ended producer reservation differs"));
                    }
                    record.producer_ended = true;
                    record.error = Some(serde_json::to_value(&error)?);
                    transaction.execute(
                        "UPDATE reservations SET record=?2 WHERE id=?1",
                        params![record.id.as_str(), text(&record)?],
                    )?;
                }
                Ok(())
            }) {
                crate::diagnostic!(
                    "managed reservation {} needs instance recovery: {recording}",
                    self.record.id
                );
            }
        }
    }
}

pub(crate) struct MemoryCharge {
    permit: Arc<WorkPermit>,
    bytes: u64,
}

impl MemoryCharge {
    pub(crate) fn bytes(&self) -> u64 {
        self.bytes
    }

    pub(crate) fn absorb(&mut self, mut other: Self) -> Result<()> {
        if !Arc::ptr_eq(&self.permit, &other.permit) {
            return Err(Error::invalid(
                "cannot transfer another reservation's memory",
            ));
        }
        self.bytes = self
            .bytes
            .checked_add(other.bytes)
            .ok_or_else(|| Error::pressure("private-memory-account-overflow"))?;
        other.bytes = 0;
        Ok(())
    }

    #[track_caller]
    pub(crate) fn resize(&mut self, bytes: u64) -> Result<()> {
        if bytes > self.bytes {
            self.grow(bytes - self.bytes)?;
        } else {
            self.permit
                .private_bytes
                .fetch_sub(self.bytes - bytes, Ordering::AcqRel);
            self.bytes = bytes;
        }
        Ok(())
    }

    pub(crate) fn retain(mut self, mapped: u64) -> Result<super::memory::RetainedMemory> {
        let retained =
            self.permit
                .namespace
                .memory
                .retain_reserved(self.bytes, mapped, &self.permit)?;
        self.bytes = 0;
        Ok(retained)
    }

    #[track_caller]
    pub(crate) fn grow(&mut self, bytes: u64) -> Result<()> {
        let caller = std::panic::Location::caller();
        self.permit.check()?;
        let total = self
            .bytes
            .checked_add(bytes)
            .ok_or_else(|| Error::pressure("private-memory-account-overflow"))?;
        let limit = self.permit.private_limit();
        #[allow(deprecated, reason = "Rust 1.88 compatibility")]
        let before = self
            .permit
            .private_bytes
            .fetch_update(Ordering::AcqRel, Ordering::Acquire, |used| {
                used.checked_add(bytes).filter(|total| *total <= limit)
            })
            .map_err(|used| private_exhausted(bytes, used, limit, caller))?;
        self.permit
            .peak_private_bytes
            .fetch_max(before + bytes, Ordering::Relaxed);
        self.bytes = total;
        Ok(())
    }
}

impl Drop for MemoryCharge {
    fn drop(&mut self) {
        self.permit
            .private_bytes
            .fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

pub(crate) struct ChargedWriter {
    file: Option<std::fs::File>,
    permit: Arc<WorkPermit>,
    _pin: Arc<super::lifetime::ObjectGuard>,
    name: String,
    authentication: Mutex<Option<Box<super::authentication::ProducerSeal>>>,
    _authentication_memory: MemoryCharge,
}

impl ChargedWriter {
    pub(crate) fn new(
        pin: Arc<super::lifetime::ObjectGuard>,
        name: &str,
        permit: Arc<WorkPermit>,
    ) -> Result<Self> {
        permit.check()?;
        let authentication_memory = permit.memory(super::authentication::PRODUCER_MEMORY)?;
        let created = (|| {
            permit.namespace.begin_member(&pin.id, name)?;
            permit.namespace.fault(
                super::faults::Point::MemberCreationIntentSaved,
                Some(permit.operation_id()),
            )?;
            let file = pin.directory.create_file(name)?;
            permit.namespace.fault(
                super::faults::Point::MemberCreated,
                Some(permit.operation_id()),
            )?;
            permit
                .namespace
                .record_open_file_state(&pin.id, name, &file, true)?;
            Ok(file)
        })();
        let file = match created {
            Ok(file) => file,
            Err(error) => {
                permit.inventory_failed.store(true, Ordering::Release);
                return Err(error);
            }
        };
        Ok(Self {
            file: Some(file),
            permit,
            _pin: pin,
            name: name.into(),
            authentication: Mutex::new(Some(Box::new(super::authentication::ProducerSeal::new()))),
            _authentication_memory: authentication_memory,
        })
    }

    pub(crate) fn sync_all(&self) -> Result<()> {
        self.authentication
            .lock()
            .map_err(|_| Error::corrupt("producer authentication lock poisoned"))?
            .as_mut()
            .expect("writer owns its authentication until drop")
            .flush(&self.permit.namespace, &self._pin.id, &self.name)?;
        self.file
            .as_ref()
            .expect("writer owns its file until drop")
            .sync_all()?;
        self.permit.namespace.record_open_file_state(
            &self._pin.id,
            &self.name,
            self.file.as_ref().expect("writer owns its file until drop"),
            true,
        )?;
        Ok(())
    }
}

impl Write for ChargedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        let authentication = self
            .authentication
            .get_mut()
            .map_err(|_| std::io::Error::other("producer authentication lock poisoned"))?
            .as_mut()
            .expect("writer owns its authentication until drop");
        if authentication.available() == 0 {
            authentication
                .flush(&self.permit.namespace, &self._pin.id, &self.name)
                .map_err(std::io::Error::other)?;
        }
        let bytes = &bytes[..bytes.len().min(authentication.available())];
        let written = self.permit.write(
            self.file.as_mut().expect("writer owns its file until drop"),
            bytes,
        )?;
        authentication.accepted(&bytes[..written]);
        Ok(written)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.permit.check().map_err(std::io::Error::other)?;
        self.file
            .as_mut()
            .expect("writer owns its file until drop")
            .flush()
    }
}

impl Drop for ChargedWriter {
    fn drop(&mut self) {
        drop(self.file.take());
        let result = (|| {
            let seal = self
                .authentication
                .get_mut()
                .map_err(|_| Error::corrupt("producer authentication lock poisoned"))?
                .take()
                .ok_or_else(|| Error::corrupt("producer authentication was already consumed"))?
                .finish(&self.permit.namespace, &self._pin.id, &self.name)?;
            self.permit
                .namespace
                .complete_member_seal(&self._pin.id, &self.name, seal)?;
            self.permit.namespace.record_file(&self._pin.id, &self.name)
        })();
        if let Err(error) = result {
            self.permit.inventory_failed.store(true, Ordering::Release);
            crate::diagnostic!(
                "managed producer {} keeps its reservation after inventory failure: {error}",
                self._pin.id
            );
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::managed::faults::{Action, Point, Specification};
    use crate::managed::{ObjectKind, ObjectState, Token};

    pub(crate) fn fixture() -> (tempfile::TempDir, Arc<Namespace>, Arc<WorkPermit>) {
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        namespace.activate().unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("producer").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: 1,
                    staging_bytes: 1024 * 1024,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap();
        (temp, namespace, permit)
    }

    fn another_permit(namespace: &Arc<Namespace>) -> Arc<WorkPermit> {
        let operation = namespace
            .accept_system_operation(
                Token::parse("other-producer").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: 1,
                    staging_bytes: 1024 * 1024,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap()
    }

    #[test]
    fn read_limits_are_admitted_once_and_version_changes_stop_work() {
        for allocation_changed in [false, true] {
            let (_temp, namespace, permit) = fixture();
            permit.check_now().unwrap();
            let limits = permit.read_limits();
            let checks = permit.control_checks.load(Ordering::Relaxed);
            std::thread::sleep(Duration::from_millis(11));
            for _ in 0..1000 {
                assert_eq!(permit.read_limits().blob_bytes, limits.blob_bytes);
                permit.check().unwrap();
            }
            assert_eq!(permit.control_checks.load(Ordering::Relaxed), checks);
            if allocation_changed {
                let mut allocation = namespace.allocation().unwrap();
                allocation.private_work_bytes /= 2;
                namespace
                    .update_allocation(allocation.version, allocation)
                    .unwrap();
            } else {
                let mut policy = namespace.policy().unwrap();
                policy.policy.work.blob_bytes /= 2;
                namespace
                    .update_policy(policy.version, policy.policy)
                    .unwrap();
            }
            assert_eq!(permit.read_limits().blob_bytes, limits.blob_bytes);
            std::thread::sleep(Duration::from_millis(11));
            assert_eq!(
                permit.check().unwrap_err().category,
                ErrorCategory::StaleVersion
            );
            assert_eq!(
                permit.check().unwrap_err().category,
                ErrorCategory::Cancelled
            );
        }
    }

    #[test]
    fn control_refresh_observes_independent_commits_and_owner_guard_closure() {
        let (_temp, namespace, permit) = fixture();
        permit.check_now().unwrap();
        let revision = namespace.work_revision.load(Ordering::Acquire);
        let mut connection = super::super::catalog::connect(&namespace.directory, false).unwrap();
        let (transaction, _) =
            super::super::catalog_io::begin(&mut connection, &namespace.directory, None).unwrap();
        transaction.execute(
            "UPDATE operations SET record=json_set(record,'$.cancelled',json('true')) WHERE id=?1",
            [permit.operation_id().as_str()],
        ).unwrap();
        transaction.commit().unwrap();
        assert_eq!(namespace.work_revision.load(Ordering::Acquire), revision);
        std::thread::sleep(CONTROL_REFRESH + Duration::from_millis(10));
        assert_eq!(
            permit.check().unwrap_err().category,
            ErrorCategory::Cancelled
        );
        drop(permit);

        let prepared = namespace
            .prepare_owner_with_token(&Token::parse("guard-refresh").unwrap())
            .unwrap();
        let guard = super::super::OwnerGuard::claim(prepared.claim.clone()).unwrap();
        namespace.register_owner(&prepared.claim).unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("owned-producer").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                Some(&prepared.claim.owner),
                WorkRequest {
                    allocation_version: 1,
                    slots: 1,
                    staging_bytes: 1024,
                    private_bytes: 1024,
                },
            )
            .unwrap();
        permit.check_now().unwrap();
        let revision = namespace.work_revision.load(Ordering::Acquire);
        drop(guard);
        assert_eq!(namespace.work_revision.load(Ordering::Acquire), revision);
        std::thread::sleep(CONTROL_REFRESH + Duration::from_millis(10));
        assert_eq!(permit.check().unwrap_err().reason_code, "owner-ended");
    }

    #[test]
    fn storage_admission_reclaims_catalog_wal_before_refusing() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        namespace.activate().unwrap();
        let wal = || {
            std::fs::metadata(namespace.path().join("catalog.sqlite-wal"))
                .map_or(0, |metadata| metadata.len())
        };
        // Writers checkpoint only past metadata_bytes / 4, capped at 64 MiB (4 MiB here).
        let mut allocation = namespace.allocation().unwrap();
        while wal() < MIB {
            allocation = namespace
                .update_allocation(allocation.version, allocation)
                .unwrap();
        }
        let before = wal();
        assert!(before < 4 * MIB);
        let charged = namespace
            .work_usage()
            .unwrap()
            .storage
            .charged_overlap_logical_bytes;
        // Admission fits only once the WAL frames are reclaimed.
        allocation.storage_bytes = Some(charged + MIB - before / 2);
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("after-wal-growth").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: allocation.version,
                    staging_bytes: MIB,
                    private_bytes: MIB,
                    slots: 1,
                },
            )
            .unwrap();
        assert!(wal() < before, "{} >= {before}", wal());
        drop(permit);
    }

    #[test]
    fn storage_admission_samples_catalog_files_after_the_writer_checkpoint() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        namespace.activate().unwrap();
        let wal = || {
            std::fs::metadata(namespace.path().join("catalog.sqlite-wal"))
                .map_or(0, |metadata| metadata.len())
        };
        namespace.truncate_catalog_wal().unwrap();
        assert_eq!(wal(), 0);
        let charged = namespace
            .work_usage()
            .unwrap()
            .storage
            .charged_overlap_logical_bytes;
        // The reservation fits only without the WAL frames that beginning its
        // transaction checkpoints.
        let mut allocation = namespace.allocation().unwrap();
        allocation.storage_bytes = Some(charged + MIB + MIB / 2);
        // Writers checkpoint only past metadata_bytes / 4, capped at 64 MiB
        // (4 MiB here); stop right after a commit crosses it so the next
        // writer truncates first.
        // The operation is accepted late so its lifetime covers the reserve.
        let mut operation = None;
        while wal() < 4 * MIB {
            if operation.is_none() && wal() >= 3 * MIB {
                operation = Some(
                    namespace
                        .accept_system_operation(
                            Token::parse("across-wal-threshold").unwrap(),
                            "build",
                            serde_json::json!({}),
                        )
                        .unwrap(),
                );
            } else {
                allocation = namespace
                    .update_allocation(allocation.version, allocation)
                    .unwrap();
            }
        }
        let before = wal();
        let permit = namespace
            .reserve(
                &operation.unwrap().id,
                None,
                WorkRequest {
                    allocation_version: allocation.version,
                    staging_bytes: MIB,
                    private_bytes: MIB,
                    slots: 1,
                },
            )
            .unwrap();
        assert!(wal() < before, "{} >= {before}", wal());
        drop(permit);
    }

    #[test]
    fn view_admission_rejects_a_superseded_policy_snapshot() {
        let (_temp, namespace, permit) = fixture();
        let operation = permit.operation_id().clone();
        drop(permit);
        let snapshot = namespace.policy().unwrap();
        let request = WorkRequest {
            allocation_version: 1,
            slots: 1,
            staging_bytes: snapshot.policy.work.staging_bytes
                / u64::from(snapshot.policy.work.workers),
            private_bytes: snapshot.policy.work.private_work_bytes
                / u64::from(snapshot.policy.work.workers),
        };
        let mut changed = snapshot.policy.clone();
        changed.work.blob_bytes /= 2;
        namespace.update_policy(snapshot.version, changed).unwrap();
        let staging = view_staging(&Arc::default(), "commit", 1);
        assert!(matches!(
            namespace.reserve_inner(&operation, None, request, Some((snapshot, staging))),
            Err(error) if error.category == ErrorCategory::StaleVersion
        ));
        assert_eq!(namespace.work_usage().unwrap().reservations, 0);
    }

    fn view_staging(exhausted: &Arc<ExhaustedStaging>, commit: &str, epoch: u64) -> ViewStaging {
        ViewStaging {
            exhausted: Arc::clone(exhausted),
            inputs: ViewInputs {
                commit: commit.into(),
                epoch,
            },
        }
    }

    /// Reserve view work once the namespace allocation leaves `headroom`
    /// bytes of storage above what is already charged.
    fn reserve_view_with_headroom(
        namespace: &Arc<Namespace>,
        token: &str,
        headroom: u64,
        staging: ViewStaging,
    ) -> Result<Arc<WorkPermit>> {
        namespace.truncate_catalog_wal().unwrap();
        let charged = namespace
            .work_usage()
            .unwrap()
            .storage
            .charged_overlap_logical_bytes;
        let mut allocation = namespace.allocation().unwrap();
        allocation.storage_bytes = Some(charged + headroom);
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let operation = namespace
            .accept_system_operation(Token::parse(token).unwrap(), "build", serde_json::json!({}))
            .unwrap();
        namespace.reserve_view(&operation.id, None, allocation.version, staging)
    }

    fn refused_for_storage(result: Result<Arc<WorkPermit>>) {
        assert!(matches!(
            result,
            Err(error) if error.reason_code == "namespace-storage-allocation"
        ));
    }

    /// A namespace whose only published generation holds `bytes`, so a view's
    /// staging estimate is twice that.
    fn published_generation(bytes: u64) -> (tempfile::TempDir, Arc<Namespace>) {
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        namespace.activate().unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("published-build").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: 1,
                    staging_bytes: 2 * bytes,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap();
        let (generation, pin) = namespace
            .create_object(ObjectKind::Generation, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload.bin", Arc::clone(&permit)).unwrap();
        writer.write_all(&vec![b'a'; bytes as usize]).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        namespace
            .publish_object(&generation.id, None, None)
            .unwrap();
        drop(permit);
        namespace
            .record_operation_result(&operation.id, Ok(serde_json::json!({})), true)
            .unwrap();
        (temp, namespace)
    }

    #[test]
    fn view_admission_fits_staging_to_storage_headroom_above_its_estimate() {
        const MIB: u64 = 1024 * 1024;
        let (_temp, namespace) = published_generation(4 * MIB);

        let policy = namespace.policy().unwrap().policy;
        let requested = (policy.work.staging_bytes / u64::from(policy.work.workers))
            .min(namespace.allocation().unwrap().staging_bytes);
        assert!(requested > 16 * MIB);
        let exhausted = Arc::new(ExhaustedStaging::default());
        let view = |token: &str, headroom: u64| {
            reserve_view_with_headroom(
                &namespace,
                token,
                headroom,
                view_staging(&exhausted, "commit", 1),
            )
        };

        // Twice the published generation is the estimate.
        refused_for_storage(view("below-estimate", 6 * MIB));
        let fitted = view("above-estimate", 16 * MIB).unwrap();
        let limit = fitted.staging_limit();
        assert!(
            (8 * MIB..=16 * MIB).contains(&limit),
            "{limit} outside the headroom"
        );
        assert_eq!(
            fitted.charge_write(limit + 1).unwrap_err().reason_code,
            "reserved-staging-exhausted"
        );
        drop(fitted);
        refused_for_storage(view("below-exhausted", 15 * MIB));
        assert!(view("above-exhausted", 24 * MIB).unwrap().staging_limit() > limit);
    }

    #[test]
    fn view_admission_forgets_exhausted_staging_for_other_views_and_inputs() {
        const MIB: u64 = 1024 * 1024;
        let (_temp, namespace) = published_generation(4 * MIB);
        let exhausted = Arc::new(ExhaustedStaging::default());
        let fitted = reserve_view_with_headroom(
            &namespace,
            "exhausted",
            16 * MIB,
            view_staging(&exhausted, "commit", 1),
        )
        .unwrap();
        assert_eq!(
            fitted
                .charge_write(fitted.staging_limit() + 1)
                .unwrap_err()
                .reason_code,
            "reserved-staging-exhausted"
        );
        drop(fitted);
        let view = |token: &str, staging: ViewStaging| {
            reserve_view_with_headroom(&namespace, token, 15 * MIB, staging)
        };

        refused_for_storage(view("same-inputs", view_staging(&exhausted, "commit", 1)));
        view("another-view", view_staging(&Arc::default(), "commit", 1)).unwrap();
        view("changed-epoch", view_staging(&exhausted, "commit", 2)).unwrap();
        view("changed-commit", view_staging(&exhausted, "other", 1)).unwrap();
        refused_for_storage(view("still-same", view_staging(&exhausted, "commit", 1)));
        exhausted.clear();
        view("published", view_staging(&exhausted, "commit", 1)).unwrap();
    }

    #[test]
    fn private_exhaustion_counts_failures_only_on_unchanged_inputs() {
        let inputs = |commit: &str, epoch| ViewInputs {
            commit: commit.into(),
            epoch,
        };
        let exhausted = ExhaustedPrivate::default();
        exhausted.record(&inputs("commit", 1), 8, "first");
        exhausted.record(&inputs("commit", 1), 4, "second");
        assert_eq!(
            exhausted.matching(&inputs("commit", 1)),
            Some((2, 8, "second".into()))
        );
        assert_eq!(exhausted.matching(&inputs("commit", 2)), None);
        assert_eq!(exhausted.matching(&inputs("other", 1)), None);
        exhausted.record(&inputs("commit", 2), 4, "changed epoch");
        assert_eq!(
            exhausted.matching(&inputs("commit", 2)),
            Some((1, 4, "changed epoch".into()))
        );
        assert_eq!(exhausted.matching(&inputs("commit", 1)), None);
        exhausted.clear();
        assert_eq!(exhausted.matching(&inputs("commit", 2)), None);
    }

    #[test]
    fn private_exhaustion_names_the_request_and_its_caller() {
        let (_temp, _namespace, permit) = fixture();
        let limit = permit.private_limit();
        let _held = permit.memory(limit - 1).unwrap();
        let line = line!() + 1;
        let Err(error) = permit.memory(2) else {
            panic!("a request past the limit must fail");
        };
        assert_eq!(error.reason_code, "reserved-private-memory-exhausted");
        assert_eq!(
            error.detail,
            format!(
                "requested 2 bytes at {}:{line} with {} of {limit} reserved private bytes in use",
                file!(),
                limit - 1
            )
        );
    }

    #[test]
    fn view_admission_fits_staging_to_the_remaining_staging_quota() {
        const MIB: u64 = 1024 * 1024;
        let (_temp, namespace) = published_generation(2 * MIB);
        let mut allocation = namespace.allocation().unwrap();
        allocation.staging_bytes = 16 * MIB;
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let operation = |token: &str| {
            namespace
                .accept_system_operation(
                    Token::parse(token).unwrap(),
                    "build",
                    serde_json::json!({}),
                )
                .unwrap()
                .id
        };
        let hold = |token: &str, staging_bytes: u64| {
            namespace
                .reserve(
                    &operation(token),
                    None,
                    WorkRequest {
                        allocation_version: allocation.version,
                        staging_bytes,
                        private_bytes: MIB,
                        slots: 1,
                    },
                )
                .unwrap()
        };

        // The view's 16 MiB share exceeds the 8 MiB the holder leaves, which
        // still covers the 4 MiB estimate.
        let holder = hold("half-staging", 8 * MIB);
        let fitted = namespace
            .reserve_view(
                &operation("fitted"),
                None,
                allocation.version,
                view_staging(&Arc::default(), "commit", 1),
            )
            .unwrap();
        assert_eq!(fitted.staging_limit(), 8 * MIB);
        drop((fitted, holder));

        let holder = hold("most-staging", 13 * MIB);
        assert!(matches!(
            namespace.reserve_view(
                &operation("below-estimate"),
                None,
                allocation.version,
                view_staging(&Arc::default(), "commit", 1),
            ),
            Err(error) if error.reason_code == "staging-allocation"
        ));
        drop(holder);
    }

    #[test]
    fn workers_and_read_bytes_are_shared_and_waiters_cancel_without_leaks() {
        let (_temp, namespace, first) = fixture();
        let second = another_permit(&namespace);
        let workers = first.parallelism(usize::MAX).unwrap();
        assert_eq!(workers.workers, namespace.reconciliation.workers);
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let second = &second;
            let worker = scope.spawn(move || {
                sent.send(()).unwrap();
                second.parallelism(1)
            });
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            second.cancel();
            assert!(
                matches!(worker.join().unwrap(), Err(error) if error.category == ErrorCategory::Cancelled)
            );
        });
        drop(workers);
        assert_eq!(namespace.reconciliation.state.lock().unwrap().workers, 0);
        // Force the same wait with bytes, without asking a tiny fixture
        // reservation to allocate the namespace's entire 64 MiB input gate.
        let resources = &namespace.reconciliation;
        resources.state.lock().unwrap().read_bytes = crate::builder::INDEX_BUILD_BATCH_BYTES;
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let first = &first;
            let worker = scope.spawn(move || {
                sent.send(()).unwrap();
                first.admit_read(1024)
            });
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            first.cancel();
            assert!(
                matches!(worker.join().unwrap(), Err(error) if error.category == ErrorCategory::Cancelled)
            );
        });
        resources.state.lock().unwrap().read_bytes = 0;
        assert_eq!(first.private_bytes.load(Ordering::Relaxed), 0);
        assert_eq!(first.read_bytes.load(Ordering::Relaxed), 0);
        drop((first, second));
        assert_eq!(namespace.work_usage().unwrap().reservations, 0);
    }

    #[test]
    fn parent_handles_are_shared_and_cancelled_waiters_do_not_leak() {
        let (_temp, namespace, first) = fixture();
        let second = another_permit(&namespace);
        let first_pins = first.admit_parents(RECONCILE_PARENT_HANDLES / 2).unwrap();
        let second_pins = second.admit_parents(RECONCILE_PARENT_HANDLES / 2).unwrap();
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let first = &first;
            let worker = scope.spawn(move || {
                let pins = first.admit_parents(1).unwrap();
                sent.send(()).unwrap();
                drop(pins);
            });
            assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
            drop(first_pins);
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
        });
        drop(second_pins);
        assert_eq!(
            namespace
                .reconciliation
                .state
                .lock()
                .unwrap()
                .parent_handles,
            0
        );

        let large = first.admit_parents(RECONCILE_PARENT_HANDLES + 8).unwrap();
        assert_eq!(
            namespace
                .reconciliation
                .state
                .lock()
                .unwrap()
                .parent_handles,
            RECONCILE_PARENT_HANDLES
        );
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let second = &second;
            let worker = scope.spawn(move || {
                sent.send(()).unwrap();
                second.admit_parents(1)
            });
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            second.cancel();
            assert!(matches!(worker.join().unwrap(), Err(error)
                if error.category == ErrorCategory::Cancelled));
        });
        drop(large);
        assert_eq!(
            namespace
                .reconciliation
                .state
                .lock()
                .unwrap()
                .parent_handles,
            0
        );
        assert_eq!(first.parent_handles.load(Ordering::Relaxed), 0);
        assert_eq!(second.parent_handles.load(Ordering::Relaxed), 0);
        assert_eq!(
            first.peak_parent_handles.load(Ordering::Relaxed),
            RECONCILE_PARENT_HANDLES + 8
        );
    }

    #[test]
    fn hash_table_growth_charges_reallocation_and_releases_unused_headroom() {
        use super::super::memory::{HashTableAllocation, hash_table_bytes, reserve_map};
        let (_temp, _namespace, permit) = fixture();
        let mut memory = permit.memory(0).unwrap();
        let mut map = std::collections::HashMap::new();
        for index in 0..4096_u32 {
            reserve_map(&mut map, 1, &mut memory).unwrap();
            map.insert(index, index);
            assert_eq!(
                memory.bytes(),
                hash_table_bytes::<(u32, u32)>(map.capacity()).unwrap()
            );
        }
        assert!(permit.peak_private_bytes() > memory.bytes());
        let capacity = map.capacity();
        let retained = memory.bytes();
        let occupied = permit.memory(permit.private_limit() - retained).unwrap();
        let error = reserve_map(&mut map, capacity + 1, &mut memory).unwrap_err();
        assert_eq!(error.category, ErrorCategory::ResourcePressure);
        assert_eq!(map.capacity(), capacity);
        assert_eq!(map.len(), 4096);
        assert_eq!(memory.bytes(), retained);
        drop(occupied);
        let mut ids = std::collections::HashSet::new();
        let mut allocation = HashTableAllocation::default();
        for id in 0..1024_u32 {
            allocation.reserve_set(&mut ids, 1, &mut memory).unwrap();
            ids.insert(id);
            assert_eq!(
                memory.bytes(),
                retained + hash_table_bytes::<u32>(ids.capacity()).unwrap()
            );
        }
        let capacity = ids.capacity();
        permit.cancel();
        assert_eq!(
            allocation
                .reserve_set(&mut ids, capacity + 1, &mut memory)
                .unwrap_err()
                .category,
            ErrorCategory::Cancelled
        );
        assert_eq!(ids.capacity(), capacity);
        drop((map, ids, memory));
        assert_eq!(permit.private_bytes.load(Ordering::Acquire), 0);
        assert!(hash_table_bytes::<u64>(usize::MAX).is_err());
    }

    #[test]
    fn hash_table_rehash_keeps_its_existing_backing_charge_after_deletions() {
        use super::super::memory::HashTableAllocation;
        use std::collections::HashMap;
        use std::hash::{BuildHasherDefault, Hasher};

        #[derive(Default)]
        struct CollidingHasher;
        impl Hasher for CollidingHasher {
            fn finish(&self) -> u64 {
                0
            }
            fn write(&mut self, _: &[u8]) {}
        }

        let (_temp, _namespace, permit) = fixture();
        let mut memory = permit.memory(0).unwrap();
        let mut allocation = HashTableAllocation::default();
        let mut map = HashMap::<u32, [u8; 64], BuildHasherDefault<CollidingHasher>>::default();
        allocation.reserve_map(&mut map, 48, &mut memory).unwrap();
        let capacity = map.capacity();
        for key in 0..capacity as u32 {
            map.insert(key, [0; 64]);
        }
        let allocated = memory.bytes();
        let surviving_key = capacity as u32 - 1;
        let address = map.get(&surviving_key).unwrap() as *const [u8; 64];
        map.retain(|&key, _| key >= capacity as u32 - 4);
        assert_eq!(map.get(&surviving_key).unwrap() as *const [u8; 64], address);
        assert!(map.capacity() < capacity / 2);
        assert!(
            allocation.bytes::<(u32, [u8; 64])>().unwrap()
                >= (capacity * std::mem::size_of::<(u32, [u8; 64])>()) as u64
        );
        let additional = map.capacity() - map.len() + 1;
        allocation
            .reserve_map(&mut map, additional, &mut memory)
            .unwrap();
        assert_eq!(map.capacity(), capacity);
        assert_eq!(memory.bytes(), allocated);

        let occupied = permit.memory(permit.private_limit() - allocated).unwrap();
        let error = allocation
            .reserve_map(&mut map, capacity, &mut memory)
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ResourcePressure);
        assert_eq!(map.len(), 4);
        assert_eq!(map.capacity(), capacity);
        assert_eq!(memory.bytes(), allocated);
        drop((map, memory, occupied));
        assert_eq!(permit.private_bytes.load(Ordering::Acquire), 0);
    }

    #[test]
    fn read_admission_waits_for_private_buffers_but_not_retained_memory() {
        let (_temp, namespace, permit) = fixture();
        let first = permit.admit_read(permit.private_limit()).unwrap();
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let permit = &permit;
            let worker = scope.spawn(move || {
                let second = permit.admit_read(128).unwrap();
                sent.send(()).unwrap();
                drop(second);
            });
            assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
            drop(first);
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
        });
        assert_eq!(namespace.reconciliation.state.lock().unwrap().read_bytes, 0);
        assert_eq!(permit.private_bytes.load(Ordering::Relaxed), 0);
        let _retained = permit.memory(permit.private_limit()).unwrap();
        assert!(matches!(permit.admit_read(1), Err(error)
            if error.reason_code == "reserved-private-memory-exhausted"));
    }

    #[test]
    fn oversized_read_claims_the_whole_shared_gate_and_releases_actual_charge() {
        let (_temp, namespace, small) = fixture();
        drop(small);
        let operation = namespace
            .accept_system_operation(
                Token::parse("large-producer").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let bytes = crate::builder::INDEX_BUILD_BATCH_BYTES + 1024;
        // Raise only this test's admitted fixture capacity, not production limits.
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.private_work_bytes = bytes * 2;
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        let mut allocation = namespace.allocation().unwrap();
        allocation.private_work_bytes = bytes * 2;
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: allocation.version,
                    staging_bytes: 1024,
                    private_bytes: bytes,
                    slots: 1,
                },
            )
            .unwrap();
        let read = permit.admit_read(bytes).unwrap();
        assert_eq!(
            namespace.reconciliation.state.lock().unwrap().read_bytes,
            crate::builder::INDEX_BUILD_BATCH_BYTES
        );
        assert_eq!(permit.private_bytes.load(Ordering::Relaxed), bytes);
        drop(read);
        assert_eq!(namespace.reconciliation.state.lock().unwrap().read_bytes, 0);
        assert_eq!(permit.private_bytes.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn simultaneous_operations_share_input_capacity_and_release_waiters() {
        let (_temp, namespace, small) = fixture();
        drop(small);
        let limit = crate::builder::INDEX_BUILD_BATCH_BYTES;
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.private_work_bytes = limit * 2;
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        let mut allocation = namespace.allocation().unwrap();
        allocation.private_work_bytes = limit * 2;
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let permits: Vec<_> = ["read-first", "read-second"]
            .into_iter()
            .map(|token| {
                let operation = namespace
                    .accept_system_operation(
                        Token::parse(token).unwrap(),
                        "build",
                        serde_json::json!({}),
                    )
                    .unwrap();
                namespace
                    .reserve(
                        &operation.id,
                        None,
                        WorkRequest {
                            allocation_version: allocation.version,
                            staging_bytes: 1024,
                            private_bytes: limit,
                            slots: 1,
                        },
                    )
                    .unwrap()
            })
            .collect();
        let first = permits[0].admit_read(limit / 2).unwrap();
        let second = permits[1].admit_read(limit / 2).unwrap();
        assert_eq!(
            namespace.reconciliation.state.lock().unwrap().read_bytes,
            limit
        );
        std::thread::scope(|scope| {
            let (sent, received) = std::sync::mpsc::channel();
            let permit = &permits[1];
            let worker = scope.spawn(move || {
                let admission = permit.admit_read(limit / 2).unwrap();
                sent.send(()).unwrap();
                drop(admission);
            });
            assert!(received.recv_timeout(Duration::from_millis(20)).is_err());
            drop(first);
            received.recv_timeout(Duration::from_secs(5)).unwrap();
            worker.join().unwrap();
        });
        assert_eq!(
            namespace.reconciliation.state.lock().unwrap().read_bytes,
            limit / 2
        );
        drop(second);
        assert_eq!(namespace.reconciliation.state.lock().unwrap().read_bytes, 0);
        assert!(
            permits
                .iter()
                .all(|permit| permit.private_bytes.load(Ordering::Relaxed) == 0)
        );
        drop(permits);
        assert_eq!(namespace.work_usage().unwrap().reservations, 0);
    }

    fn recover(namespace: &Namespace) -> Vec<crate::managed::MaintenanceIssue> {
        let mut cursor = None;
        let mut issues = Vec::new();
        for _ in 0..64 {
            let result = namespace.recover_pass(cursor).unwrap();
            issues.extend(result.issues);
            cursor = result.next;
            if cursor.is_none() {
                return issues;
            }
        }
        panic!("producer recovery did not complete its bounded traversal");
    }

    fn member(namespace: &Namespace, object: &Id) -> crate::managed::FileRecord {
        namespace
            .read(|connection| {
                let encoded: String = connection.query_row(
                    "SELECT record FROM members WHERE object_id=?1 AND name='payload'",
                    [object.as_str()],
                    |row| row.get(0),
                )?;
                Ok(serde_json::from_str(&encoded)?)
            })
            .unwrap()
    }

    #[test]
    fn intended_proof_hashes_every_accepted_byte_across_bounded_batches() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        let bytes: Vec<u8> = (0..(crate::managed::authentication::BLOCK_BYTES * 67 + 3))
            .map(|index| (index % 251) as u8)
            .collect();
        for fragment in bytes.chunks(3079) {
            writer.write_all(fragment).unwrap();
        }
        writer.sync_all().unwrap();
        assert!(member(&namespace, &object.id).seal.is_none());
        drop(writer);
        let record = member(&namespace, &object.id);
        assert!(!record.producer_open);
        let seal = record.seal.unwrap();
        assert_eq!(seal.length, bytes.len() as u64);
        assert_eq!(seal.blocks, 68);
        let mut manifest = crate::managed::authentication::manifest_hasher();
        namespace.read(|connection| {
            for (index, chunk) in bytes.chunks(crate::managed::authentication::BLOCK_BYTES).enumerate() {
                let (length, digest): (u32, Vec<u8>) = connection.query_row(
                    "SELECT length,digest FROM member_seals WHERE object_id=?1 AND name='payload' AND block_index=?2",
                    rusqlite::params![object.id.as_str(), i64::try_from(index).unwrap()],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )?;
                assert_eq!(length as usize, chunk.len());
                assert_eq!(digest.as_slice(), blake3::hash(chunk).as_bytes());
                crate::managed::authentication::hash_block(&mut manifest,
                    &crate::managed::authentication::Block {
                        index: index as u64, length,
                        digest: digest.try_into().unwrap(),
                    });
            }
            Ok(())
        }).unwrap();
        assert_eq!(seal.manifest, *manifest.finalize().as_bytes());
        assert!(
            permit.peak_private_bytes.load(Ordering::Acquire)
                >= crate::managed::authentication::PRODUCER_MEMORY
        );
    }

    #[test]
    fn intended_proof_does_not_adopt_changed_output_before_producer_close() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        let intended = b"original producer bytes";
        writer.write_all(intended).unwrap();
        writer.sync_all().unwrap();
        let changed = vec![b'x'; intended.len()];
        std::fs::write(pin.directory.path().join("payload"), &changed).unwrap();
        drop(writer);
        assert_eq!(
            member(&namespace, &object.id).seal,
            Some(crate::managed::MemberSeal::bounded(intended).unwrap())
        );
        assert_ne!(
            member(&namespace, &object.id).seal,
            Some(crate::managed::MemberSeal::bounded(&changed).unwrap())
        );
    }

    #[cfg(windows)]
    #[test]
    fn publication_authentication_keeps_the_admitted_deadline_after_policy_reduction() {
        let (_temp, namespace, permit) = fixture();
        let admitted_deadline = permit.deadline();
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.operation_timeout_ms = 1;
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        assert_eq!(
            super::super::verification::member_authentication_deadline(&namespace, Some(&permit))
                .unwrap(),
            admitted_deadline
        );
        let before = Instant::now();
        let unreserved_deadline =
            super::super::verification::member_authentication_deadline(&namespace, None).unwrap();
        assert!(unreserved_deadline >= before + Duration::from_millis(1));
        assert!(unreserved_deadline <= Instant::now() + Duration::from_millis(1));
        assert_eq!(
            permit.check_now().unwrap_err().category,
            ErrorCategory::StaleVersion
        );
    }

    #[cfg(windows)]
    #[test]
    fn closed_publication_authentication_obeys_the_existing_work_budget() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        writer.write_all(&[b'a'; 8192]).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        let sealed = member(&namespace, &object.id);
        let occupied = permit
            .memory(permit.private_limit() - super::super::verification::MEMORY_BYTES + 1)
            .unwrap();
        let error = namespace
            .record_file_with_permit(&object.id, "payload", Some(&permit))
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::ResourcePressure);
        assert_eq!(member(&namespace, &object.id), sealed);
        drop(occupied);
        assert_eq!(
            namespace
                .record_file_with_permit(&object.id, "payload", Some(&permit))
                .unwrap()
                .seal,
            sealed.seal
        );
        assert_eq!(permit.private_bytes.load(Ordering::Acquire), 0);
        permit.cancel();
        let error = namespace
            .record_file_with_permit(&object.id, "payload", Some(&permit))
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Cancelled);
        assert_eq!(member(&namespace, &object.id).seal, sealed.seal);
    }

    #[test]
    fn intended_proof_retries_exact_rows_after_postcommit_response_loss() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        let bytes = [b'x'; crate::managed::authentication::BLOCK_BYTES];
        writer.write_all(&bytes).unwrap();
        namespace
            .install_test_fault(Specification {
                point: Point::CatalogAfterCommit,
                operation: None,
                skip_hits: 0,
                action: Action::Error {
                    category: ErrorCategory::Io,
                },
            })
            .unwrap();
        let error = writer.sync_all().unwrap_err();
        assert_eq!(error.committed_state, super::super::CommitState::Committed);
        writer.sync_all().unwrap();
        drop(writer);
        assert_eq!(
            member(&namespace, &object.id).seal,
            Some(crate::managed::MemberSeal::bounded(&bytes).unwrap())
        );
        let blocks: u64 = namespace
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT count(*) FROM member_seals WHERE object_id=?1 AND name='payload'",
                    [object.id.as_str()],
                    |row| super::super::catalog::unsigned(row, 0),
                )?)
            })
            .unwrap();
        assert_eq!(blocks, 1);
    }

    #[test]
    fn intended_proof_completion_crashes_never_invent_missing_content_evidence() {
        for point in [Point::MemberSealBeforeCommit, Point::MemberSealAfterCommit] {
            let (_temp, namespace, permit) = fixture();
            let (object, pin) = namespace
                .create_object(ObjectKind::BuildStage, None, &permit)
                .unwrap();
            let mut writer =
                ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
            writer.write_all(b"intended output").unwrap();
            writer.sync_all().unwrap();
            namespace
                .install_test_fault(Specification {
                    point,
                    operation: Some(permit.operation_id().clone()),
                    skip_hits: 0,
                    action: Action::Error {
                        category: ErrorCategory::Io,
                    },
                })
                .unwrap();
            drop(writer);
            assert!(member(&namespace, &object.id).producer_open);
            drop((pin, permit));
            assert_eq!(namespace.work_usage().unwrap().reservations, 1);
            let issues = recover(&namespace);
            let expected = if point == Point::MemberSealBeforeCommit {
                assert_eq!(issues.len(), 1);
                assert_eq!(issues[0].error["reason_code"], "member-content-unsealed");
                assert!(member(&namespace, &object.id).seal.is_none());
                ObjectState::Quarantined
            } else {
                assert!(issues.is_empty());
                assert!(!member(&namespace, &object.id).producer_open);
                assert_eq!(
                    member(&namespace, &object.id).seal,
                    Some(crate::managed::MemberSeal::bounded(b"intended output").unwrap())
                );
                ObjectState::Retired
            };
            assert_eq!(namespace.object(&object.id).unwrap().state, expected);
            assert_eq!(namespace.work_usage().unwrap().reservations, 0);
        }
    }

    #[test]
    fn live_writer_blocks_publication_even_after_sync_until_its_handle_is_closed() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        writer.write_all(b"first output").unwrap();
        writer.sync_all().unwrap();
        let error = namespace
            .publish_object(&object.id, None, None)
            .unwrap_err();
        assert_eq!(error.reason_code, "object-producers-not-sealed");
        writer.write_all(b" after sync").unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        namespace.publish_object(&object.id, None, None).unwrap();
        assert!(ChargedWriter::new(Arc::clone(&pin), "late-output", Arc::clone(&permit)).is_err());
        assert_eq!(
            std::fs::read(pin.directory.path().join("payload")).unwrap(),
            b"first output after sync"
        );
        assert!(!pin.directory.path().join("late-output").exists());
    }

    #[test]
    fn failed_member_creation_keeps_unknown_files_and_releases_only_ended_work() {
        for point in [Point::MemberCreationIntentSaved, Point::MemberCreated] {
            let (_temp, namespace, permit) = fixture();
            let (object, pin) = namespace
                .create_object(ObjectKind::BuildStage, None, &permit)
                .unwrap();
            namespace
                .install_test_fault(Specification {
                    point,
                    operation: None,
                    skip_hits: 0,
                    action: Action::Error {
                        category: ErrorCategory::Io,
                    },
                })
                .unwrap();
            assert!(
                ChargedWriter::new(Arc::clone(&pin), "uncertain", Arc::clone(&permit)).is_err()
            );
            let path = pin.directory.path().join("uncertain");
            if point == Point::MemberCreated {
                std::fs::write(&path, b"never adopt this unknown content").unwrap();
            }
            drop((pin, permit));
            assert_eq!(namespace.work_usage().unwrap().reservations, 1);
            assert!(recover(&namespace).is_empty());
            let usage = namespace.work_usage().unwrap();
            assert_eq!(usage.reservations, 0);
            assert_eq!(usage.reserved_slots, 0);
            let state = namespace.object(&object.id).unwrap().state;
            if point == Point::MemberCreated {
                assert_eq!(state, ObjectState::Quarantined);
                assert_eq!(
                    usage.storage.uncertain_staging_charge_bytes + usage.object_logical_bytes,
                    1024 * 1024
                );
                assert_eq!(
                    std::fs::read(path).unwrap(),
                    b"never adopt this unknown content"
                );
                assert!(!namespace.eligibility(&object.id).unwrap().eligible);
            } else {
                assert_eq!(state, ObjectState::Retired);
                assert_eq!(usage.storage.uncertain_staging_charge_bytes, 0);
                assert!(namespace.eligibility(&object.id).unwrap().eligible);
            }
        }
    }

    #[test]
    fn producer_recovery_quarantines_modified_closed_output_without_reinventoring_it() {
        let (_temp, namespace, permit) = fixture();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer =
            ChargedWriter::new(Arc::clone(&pin), "payload", Arc::clone(&permit)).unwrap();
        writer.write_all(b"original").unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        let path = pin.directory.path().join("payload");
        std::fs::write(&path, b"external replacement contents").unwrap();
        permit.inventory_failed.store(true, Ordering::Release);
        drop((pin, permit));
        let issues = recover(&namespace);
        assert_eq!(issues.len(), 1);
        assert_eq!(issues[0].error["reason_code"], "recovery-member-modified");
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Quarantined
        );
        assert_eq!(namespace.work_usage().unwrap().reservations, 0);
        assert_eq!(
            std::fs::read(path).unwrap(),
            b"external replacement contents"
        );
    }
}
