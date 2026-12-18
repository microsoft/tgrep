// Copyright (c) Microsoft Corporation. All rights reserved.

use super::catalog::{object_row, save_object, sql_integer, text};
use super::clock::{IdleEvidence, advance_idle};
use super::lifetime::{ActivityGuard, lock_error};
use super::storage::{Directory, allocated_bytes};
use super::{
    CatalogCursor, CommitState, Error, ErrorCategory, FileIdentity, FileRecord, Id, Measurement,
    Namespace, ObjectKind, ObjectRecord, ObjectState, OperationRecord, OperationState, Result,
};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReferenceCount {
    pub kind: String,
    pub count: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::managed::faults::{Action, Point, Specification};
    use crate::managed::policy::Retention;
    use crate::managed::{Token, WorkRequest};
    use std::io::Write;

    fn pass(namespace: &Arc<Namespace>, name: &str) -> CollectionProgress {
        let policy = namespace.policy().unwrap();
        let request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let operation = namespace
            .accept_system_operation(
                Token::parse(name).unwrap(),
                "collection",
                serde_json::to_value(&request).unwrap(),
            )
            .unwrap();
        namespace.collect_pass(&operation.id, &request).unwrap()
    }

    fn authenticated_fixture(
        bytes: &[u8],
    ) -> (
        tempfile::TempDir,
        Arc<Namespace>,
        ObjectRecord,
        std::path::PathBuf,
    ) {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.collection.max_pages = 64;
        policy.collection.chunk_bytes = 4096;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let (object, path) = payload(
            &namespace,
            "authentication-input",
            bytes,
            ObjectState::Retired,
        );
        (temp, namespace, object, path)
    }

    /// A sealed build stage holding `bytes`, left `Published` or `Retired`.
    fn payload(
        namespace: &Arc<Namespace>,
        token: &str,
        bytes: &[u8],
        state: ObjectState,
    ) -> (ObjectRecord, std::path::PathBuf) {
        let operation = namespace
            .accept_system_operation(Token::parse(token).unwrap(), "build", serde_json::json!({}))
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: namespace.allocation().unwrap().version,
                    staging_bytes: 1024 * 1024 + bytes.len() as u64,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let path = pin.directory.path().join("payload.bin");
        let mut writer = crate::managed::work::ChargedWriter::new(
            Arc::clone(&pin),
            "payload.bin",
            Arc::clone(&permit),
        )
        .unwrap();
        writer.write_all(bytes).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        let published = state == ObjectState::Published;
        if published {
            namespace.publish_object(&object.id, None, None).unwrap();
        }
        drop((pin, permit));
        if state == ObjectState::Retired {
            namespace
                .transaction(|transaction| {
                    let mut object = object_row(transaction, &object.id)?;
                    object.state = ObjectState::Retired;
                    save_object(transaction, &mut object)
                })
                .unwrap();
        }
        namespace
            .record_operation_result(&operation.id, Ok(serde_json::json!({})), published)
            .unwrap();
        let object = namespace.object(&object.id).unwrap();
        assert_eq!(object.state, state);
        (object, path)
    }

    #[cfg(windows)]
    fn fixture_member(namespace: &Namespace, object: &Id) -> FileRecord {
        namespace
            .read(|connection| {
                let record: String = connection.query_row(
                    "SELECT record FROM members WHERE object_id=?1 AND name='payload.bin'",
                    [object.as_str()],
                    |row| row.get(0),
                )?;
                Ok(serde_json::from_str(&record)?)
            })
            .unwrap()
    }

    fn request_pass(
        namespace: &Arc<Namespace>,
        request: &CollectionRequest,
        token: &str,
    ) -> CollectionProgress {
        let operation = namespace
            .accept_system_operation(
                Token::parse(token).unwrap(),
                "collection",
                serde_json::to_value(request).unwrap(),
            )
            .unwrap();
        namespace.collect_pass(&operation.id, request).unwrap()
    }

    /// Continues policy-bounded passes until one reports an error or the sweep
    /// ends, so members larger than one pass's byte budget finish verifying.
    fn sweep(namespace: &Arc<Namespace>, token: &str) -> CollectionProgress {
        let policy = namespace.policy().unwrap();
        let mut request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let mut total = CollectionProgress::default();
        for sequence in 0..16 {
            let progress = request_pass(namespace, &request, &format!("{token}-{sequence}"));
            total.errors += progress.errors;
            total.logical_bytes_reclaimed += progress.logical_bytes_reclaimed;
            total.recovered_logical_bytes += progress.recovered_logical_bytes;
            total.details.extend(progress.details);
            total.verification_context_retained = progress.verification_context_retained;
            request.cursor = progress.next;
            if total.errors != 0 || request.cursor.is_none() {
                return total;
            }
        }
        panic!("collection sweep did not finish: {total:?}");
    }

    fn cached_prefix(namespace: &Arc<Namespace>, token: &str) -> (CollectionRequest, u32) {
        let mut request = CollectionRequest {
            policy_version: namespace.policy().unwrap().version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds {
                max_duration_ms: 1000,
                max_examined: 1,
                max_removed: 1,
                max_delete_bytes: 4096,
                max_pages: 1,
            },
            cursor: None,
            protect: Vec::new(),
        };
        let mut bytes = 0;
        let mut restarts = 0;
        for sequence in 0..8 {
            let result = request_pass(namespace, &request, &format!("{token}-{sequence}"));
            assert_eq!(result.errors, 0, "{result:?}");
            assert_eq!(result.logical_bytes_reclaimed, 0);
            assert!(result.verification_bytes <= 4096);
            bytes += result.verification_bytes;
            restarts += result.verification_restarts;
            request.cursor = result.next;
            if result.verification_context_retained && bytes >= 4096 {
                break;
            }
        }
        assert_eq!(bytes, 4096);
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            4096
        );
        (request, restarts)
    }

    /// Each verification page bounds its native evidence checks, not its
    /// throughput: a member larger than one page verifies in full pages, and
    /// only the last page of a pass may stop short (deadline, byte allowance or
    /// member end).
    #[test]
    fn large_members_verify_in_multi_mib_pages() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.collection.max_delete_bytes = 32 * 1024 * 1024;
        policy.collection.chunk_bytes = 32 * 1024 * 1024;
        policy.collection.max_pages = 256;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let bytes: Vec<u8> = (0..9 * 1024 * 1024 + 123_u32)
            .map(|index| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
            .collect();
        let operation = namespace
            .accept_system_operation(
                Token::parse("large-member").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &operation.id,
                None,
                WorkRequest {
                    allocation_version: namespace.allocation().unwrap().version,
                    staging_bytes: bytes.len() as u64 + 1024 * 1024,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap();
        let (object, pin) = namespace
            .create_object(ObjectKind::BuildStage, None, &permit)
            .unwrap();
        let mut writer = crate::managed::work::ChargedWriter::new(
            Arc::clone(&pin),
            "payload.bin",
            Arc::clone(&permit),
        )
        .unwrap();
        writer.write_all(&bytes).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        drop((pin, permit));
        namespace.retire_preparing(&object.id).unwrap();
        namespace
            .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
            .unwrap();
        let members: u32 = namespace
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT COUNT(*) FROM members WHERE object_id=?1",
                    [object.id.as_str()],
                    |row| row.get(0),
                )?)
            })
            .unwrap();
        let policy = namespace.policy().unwrap();
        let mut request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let (mut passes, mut pages, mut verified) = (0_u32, 0_u32, 0_u64);
        while namespace.object(&object.id).unwrap().state != ObjectState::Removed {
            assert!(passes < 64, "collection did not finish the member");
            let progress = request_pass(&namespace, &request, &format!("large-{passes}"));
            assert_eq!(progress.errors, 0, "{progress:?}");
            passes += 1;
            pages += progress.verification_pages;
            verified += progress.verification_bytes;
            request.cursor = progress.next;
        }
        assert!(verified >= bytes.len() as u64, "{verified}");
        // Every pass may end each member it touches with one partial page.
        let full_pages = u32::try_from(verified / (4 * 1024 * 1024)).unwrap();
        assert!(
            pages <= full_pages + passes * members,
            "{pages} pages over {passes} passes and {members} members"
        );
    }

    #[test]
    fn timestamp_drift_is_not_authority_and_original_payload_still_collects() {
        let (_temp, namespace, object, path) = authenticated_fixture(&[b'a'; 8193]);
        let file = File::options().write(true).open(&path).unwrap();
        let before = super::super::storage::file_change(&file).unwrap();
        file.set_times(
            std::fs::FileTimes::new()
                .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1_600_000_000)),
        )
        .unwrap();
        assert_ne!(super::super::storage::file_change(&file).unwrap(), before);
        drop(file);
        let result = pass(&namespace, "changed-timestamp");
        assert_eq!(result.errors, 0, "{result:?}");
        assert_eq!(result.removed, 1);
        assert_eq!(result.logical_bytes_reclaimed, object.logical_bytes);
        assert!(result.verification_bytes >= 8193);
        assert!(!path.exists());
    }

    #[test]
    fn competing_control_cleanup_keeps_the_selected_object_pending_and_resumable() {
        use crate::managed::OwnerGuard;
        use crate::managed::faults::Stage;

        let (_temp, namespace, object, path) = authenticated_fixture(&[b'a'; 4096]);
        let owner = namespace.prepare_owner().unwrap();
        let guard = OwnerGuard::claim(owner.claim.clone()).unwrap();
        namespace.register_owner(&owner.claim).unwrap();
        namespace.release_owner(&owner.claim).unwrap();
        drop(guard);
        let name = format!("{}.json", owner.claim.owner);
        let fault = namespace
            .install_test_fault(Specification {
                point: Point::ControlIntentSaved,
                operation: None,
                skip_hits: 0,
                action: Action::Pause { timeout_ms: 10_000 },
            })
            .unwrap();
        let (progress, removal, reached) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| namespace.remove_owned_control("owners", &name));
            let deadline = Instant::now() + Duration::from_secs(5);
            let reached = loop {
                if namespace.test_fault_status().unwrap().unwrap().stage == Stage::Waiting {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            let progress = pass(&namespace, "control-contention");
            namespace.release_test_fault(&fault.ticket).unwrap();
            (progress, worker.join().unwrap(), reached)
        });
        assert!(reached, "the active control verifier was not retained");
        assert!(removal.unwrap().removed);
        assert_eq!(progress.errors, 0, "{progress:?}");
        assert_eq!(progress.skipped, 1);
        assert_eq!(progress.removed, 0);
        assert_eq!(progress.logical_bytes_reclaimed, object.logical_bytes);
        assert_eq!(
            progress
                .next
                .as_ref()
                .and_then(|cursor| cursor.current.as_ref()),
            Some(&object.id)
        );
        assert_eq!(progress.details[0].reasons, ["control-verifier-active"]);
        assert_eq!(
            progress.details[0].error.as_ref().unwrap()["category"],
            "busy"
        );
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::PendingDeletion
        );
        assert!(!path.exists());
        let resumed = request_pass(
            &namespace,
            &CollectionRequest {
                policy_version: namespace.policy().unwrap().version,
                allocation_version: namespace.allocation().unwrap().version,
                bounds: CollectionBounds::from_policy(
                    &namespace.policy().unwrap().policy.collection,
                ),
                cursor: progress.next,
                protect: Vec::new(),
            },
            "after-control-contention",
        );
        assert_eq!(resumed.errors, 0, "{resumed:?}");
        assert_eq!(resumed.removed, 1);
        assert_eq!(resumed.recovered_objects, 1);
        assert_eq!(
            resumed.logical_bytes_reclaimed + resumed.recovered_logical_bytes,
            0
        );
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
    }

    #[test]
    fn discarded_verification_restarts_before_accepting_a_changed_earlier_prefix() {
        let original = vec![b'a'; 128 * 1024 + 17];
        let (_temp, namespace, _object, path) = authenticated_fixture(&original);
        let (request, _) = cached_prefix(&namespace, "prefix");
        assert!(namespace.discard_idle_verification(false).unwrap());
        let mut writer = File::options().write(true).open(&path).unwrap();
        writer.write_all(b"changed prefix").unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        let result = request_pass(&namespace, &request, "changed-prefix");
        assert_eq!(result.errors, 1, "{result:?}");
        assert_eq!(
            result.logical_bytes_reclaimed + result.recovered_logical_bytes,
            0
        );
        assert!(!result.verification_context_retained);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            original.len() as u64
        );
        assert!(std::fs::read(&path).unwrap().starts_with(b"changed prefix"));
    }

    #[test]
    fn independent_read_only_inventory_preserves_verification_progress() {
        let original = vec![b'a'; 128 * 1024 + 17];
        let (_temp, namespace, _object, path) = authenticated_fixture(&original);
        let (request, _) = cached_prefix(&namespace, "inspection");
        let expected_path = crate::managed::NativePath::from_path(&path).unwrap();
        let mut cursor = None;
        let mut found = false;
        let mut payload_error = None;
        for _ in 0..32 {
            let page = namespace.inventory_page(cursor.take()).unwrap();
            for entry in page.entries {
                if entry.path == expected_path {
                    found = true;
                    payload_error = entry.error;
                }
            }
            cursor = page.next;
            if cursor.is_none() {
                break;
            }
        }
        assert!(cursor.is_none(), "bounded fixture inventory did not finish");
        assert!(found, "inventory did not inspect the retained member");
        let resumed = request_pass(&namespace, &request, "inspection-resume");
        assert_eq!(
            resumed.errors, 0,
            "read-only inspection invalidated collection; inventory={payload_error:?}, resumed={resumed:?}"
        );
        assert!(payload_error.is_none());
        assert!(resumed.verification_context_retained);
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            8192
        );
    }

    #[test]
    fn a_competing_traversal_skips_rather_than_discarding_a_retained_proof() {
        let (_temp, namespace, retained, _path) =
            authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        let (other, other_path) = payload(
            &namespace,
            "other-input",
            &[b'b'; 4096],
            ObjectState::Retired,
        );
        // The verdict must not depend on how long a loaded host takes between
        // passes: the retained proof stays valid for the whole test.
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.cursor_lifetime_ms = 24 * 60 * 60 * 1000;
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        let (request, _) = cached_prefix(&namespace, "prefix");
        let paused = request.cursor.clone().unwrap();
        assert_eq!(paused.current.as_ref(), Some(&retained.id));
        let competing = request_pass(
            &namespace,
            &CollectionRequest {
                bounds: CollectionBounds::from_policy(
                    &namespace.policy().unwrap().policy.collection,
                ),
                cursor: Some(CollectionCursor {
                    current: Some(other.id.clone()),
                    current_use: Some(namespace.object(&other.id).unwrap().use_sequence),
                    ..paused
                }),
                ..request.clone()
            },
            "competing",
        );
        assert_eq!(competing.errors, 0, "{competing:?}");
        assert_eq!(competing.verification_restarts, 0, "{competing:?}");
        assert!(!competing.verification_context_retained);
        assert_eq!(competing.skipped, 1);
        assert_eq!(competing.details[0].object, other.id);
        assert_eq!(competing.details[0].reasons, ["member-verifier-retained"]);
        assert!(namespace.object(&other.id).unwrap().error.is_none());
        assert!(other_path.exists());
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            4096
        );

        let resumed = request_pass(&namespace, &request, "resume");
        assert_eq!(resumed.errors, 0, "{resumed:?}");
        assert_eq!(resumed.verification_restarts, 0, "{resumed:?}");
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            8192
        );

        let drained = sweep(&namespace, "drain");
        assert_eq!(drained.errors, 0, "{drained:?}");
        for id in [&retained.id, &other.id] {
            assert_eq!(namespace.object(id).unwrap().state, ObjectState::Removed);
        }
    }

    /// Keeps a retained proof valid for the whole test, so the verdict does not
    /// depend on how long a loaded host takes between passes.
    fn retain_proofs_for_a_day(namespace: &Namespace, retention: Option<Retention>) {
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.cursor_lifetime_ms = 24 * 60 * 60 * 1000;
        if let Some(retention) = retention {
            policy.policy.retention = retention;
        }
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
    }

    fn verified_prefix_bytes(namespace: &Namespace) -> serde_json::Value {
        namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"].clone()
    }

    /// Reserves for a new system operation of `kind`.
    fn hold(
        namespace: &Arc<Namespace>,
        request: &CollectionRequest,
        token: &str,
        kind: &str,
        private_bytes: u64,
        slots: u32,
    ) -> Result<Arc<crate::managed::WorkPermit>> {
        let operation = namespace
            .accept_system_operation(Token::parse(token).unwrap(), kind, serde_json::json!({}))
            .unwrap();
        namespace.reserve(
            &operation.id,
            None,
            WorkRequest {
                allocation_version: request.allocation_version,
                staging_bytes: 4096,
                private_bytes,
                slots,
            },
        )
    }

    /// Shared private work memory not yet reserved or retained.
    fn free_shared_private_bytes(namespace: &Namespace) -> u64 {
        let usage = namespace.work_usage().unwrap();
        namespace
            .allocation()
            .unwrap()
            .private_work_bytes
            .min(namespace.policy().unwrap().policy.work.private_work_bytes)
            - usage.reserved_private_bytes
            - usage.memory.unreserved_retained_private_estimate_bytes
    }

    #[test]
    fn a_pass_that_cannot_reserve_work_keeps_the_retained_proof() {
        let (_temp, namespace, _object, _path) =
            authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        retain_proofs_for_a_day(&namespace, None);
        let (request, _) = cached_prefix(&namespace, "prefix");
        let workers = namespace.policy().unwrap().policy.work.workers;
        let lane = hold(&namespace, &request, "lane-holder", "collection", 4096, 1).unwrap();
        // Another pass in the lane leaves every shared slot to foreground work.
        let slots = hold(&namespace, &request, "slot-holder", "build", 4096, workers).unwrap();
        let starved = namespace
            .accept_system_operation(
                Token::parse("starved").unwrap(),
                "collection",
                serde_json::to_value(&request).unwrap(),
            )
            .unwrap();
        let error = namespace.collect_pass(&starved.id, &request).unwrap_err();
        assert_eq!(error.reason_code, "work-slot-allocation", "{error:?}");
        assert_eq!(verified_prefix_bytes(&namespace), 4096);

        drop(lane);
        drop(slots);
        let resumed = request_pass(&namespace, &request, "resume");
        assert_eq!(resumed.errors, 0, "{resumed:?}");
        assert_eq!(resumed.verification_restarts, 0, "{resumed:?}");
        assert_eq!(verified_prefix_bytes(&namespace), 8192);
    }

    #[test]
    fn a_pass_progresses_while_foreground_work_holds_every_shared_slot_and_byte() {
        let (_temp, namespace, object, _path) = authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        retain_proofs_for_a_day(&namespace, None);
        let (request, _) = cached_prefix(&namespace, "prefix");
        let workers = namespace.policy().unwrap().policy.work.workers;
        let build = hold(
            &namespace,
            &request,
            "build",
            "build",
            free_shared_private_bytes(&namespace),
            workers,
        )
        .unwrap();
        let Err(refused) = hold(&namespace, &request, "refused", "build", 4096, 1) else {
            panic!("a build was admitted past the shared private budget");
        };
        assert_eq!(
            refused.reason_code, "private-work-allocation",
            "{refused:?}"
        );

        let pass = request_pass(&namespace, &request, "during-build");
        assert_eq!(pass.errors, 0, "{pass:?}");
        assert_eq!(pass.verification_restarts, 0, "{pass:?}");
        assert_eq!(verified_prefix_bytes(&namespace), 8192);
        let drained = sweep(&namespace, "drain-during-build");
        assert_eq!(drained.errors, 0, "{drained:?}");
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
        drop(build);
    }

    #[test]
    fn readers_take_shared_memory_left_while_a_pass_holds_its_lane() {
        let (_temp, namespace, _object, _path) = authenticated_fixture(b"lane");
        let request = CollectionRequest {
            policy_version: namespace.policy().unwrap().version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&namespace.policy().unwrap().policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let shared = free_shared_private_bytes(&namespace) - 128 * 1024;
        let _build = hold(&namespace, &request, "build", "build", shared, 1).unwrap();
        let _lane = hold(&namespace, &request, "lane", "collection", 1024 * 1024, 1).unwrap();
        let reader = namespace.verification_scratch(64 * 1024).unwrap();
        let Err(error) = namespace.verification_scratch(128 * 1024) else {
            panic!("a reader was admitted past the shared private budget");
        };
        assert_eq!(
            error.reason_code, "retained-private-allocation",
            "{error:?}"
        );
        drop(reader);
    }

    #[test]
    fn collection_keeps_a_reserved_entry_in_a_full_operation_queue() {
        // Bounding receipts at the shared queue makes the receipt limit the
        // first one reached; it keeps the same reserve.
        for (collection_first, receipt_bound) in
            [(false, false), (true, false), (false, true), (true, true)]
        {
            let temp = tempfile::tempdir().unwrap();
            let mut policy = crate::managed::policy::fixture_policy();
            if receipt_bound {
                policy.work.max_receipts = policy.work.queue_items + policy.work.workers;
            }
            let namespace =
                Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
            namespace.activate().unwrap();
            let accept = |token: &str, kind: &str| {
                namespace.accept_system_operation(
                    Token::parse(token).unwrap(),
                    kind,
                    serde_json::json!({}),
                )
            };
            let limit = if receipt_bound {
                "operation-receipt-limit"
            } else {
                "operation-queue-limit"
            };
            let refused = |token: &str, kind: &str| {
                let error = accept(token, kind).unwrap_err();
                assert_eq!(error.reason_code, limit, "{receipt_bound}: {error:?}");
            };
            let work = namespace.policy().unwrap().policy.work;
            // A collection on the maintenance worker leaves all shared capacity
            // to other work.
            if collection_first {
                accept("collection-0", "collection").unwrap();
            }
            for sequence in 0..work.queue_items + work.workers {
                accept(&format!("build-{sequence}"), "build").unwrap();
            }
            refused("build-overflow", "build");
            if !collection_first {
                accept("collection-0", "collection").unwrap();
            }
            // A second collection waits in the reserved entry; a third does not fit.
            accept("collection-1", "collection").unwrap();
            refused("collection-2", "collection");
            refused("build-late", "build");
        }
    }

    #[test]
    fn a_collection_pass_runs_while_builds_hold_the_receipt_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.workers = 1;
        policy.work.queue_items = 1;
        policy.work.max_receipts = 2;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        // The daemon holds the receipt of every queued or running job.
        let builds: Vec<_> = ["build-0", "build-1"]
            .into_iter()
            .map(|token| {
                let build = namespace
                    .accept_system_operation(
                        Token::parse(token).unwrap(),
                        "build",
                        serde_json::json!({}),
                    )
                    .unwrap();
                namespace.hold_operation(&build.id).unwrap()
            })
            .collect();
        let policy = namespace.policy().unwrap();
        let request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let collections: Vec<_> = ["collection-0", "collection-1"]
            .into_iter()
            .map(|token| {
                namespace
                    .accept_system_operation(
                        Token::parse(token).unwrap(),
                        "collection",
                        serde_json::to_value(&request).unwrap(),
                    )
                    .unwrap()
            })
            .collect();
        let queued: Vec<_> = collections
            .iter()
            .map(|collection| namespace.hold_operation(&collection.id).unwrap())
            .collect();
        let progress = namespace
            .collect_pass(&collections[0].id, &request)
            .unwrap();
        assert_eq!(progress.errors, 0, "{progress:?}");
        // The reserve is bounded like the catalog's.
        let Err(error) = namespace.hold_operation(&Id::new().unwrap()) else {
            panic!("a fifth receipt reader was held");
        };
        assert_eq!(error.reason_code, "operation-reader-limit", "{error:?}");
        drop((builds, queued));
    }

    #[test]
    fn scheduled_passes_continue_while_builds_and_client_collections_hold_the_receipt_limit() {
        use crate::managed::{OperationToken, OwnerGuard};

        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.workers = 1;
        policy.work.queue_items = 1;
        policy.work.max_receipts = 3;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let prepared = namespace.prepare_owner().unwrap();
        let owner = OwnerGuard::claim(prepared.claim).unwrap();
        namespace.register_owner(owner.registration()).unwrap();
        let policy = namespace.policy().unwrap();
        let request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let client = |sequence: u64| OperationToken {
            scope: owner.registration().owner.clone(),
            sequence,
            token: Token::parse(format!("client-collection-{sequence}")).unwrap(),
        };
        let accept_client = |sequence: u64| {
            namespace.accept_operation(
                client(sequence),
                "collection",
                serde_json::to_value(&request).unwrap(),
            )
        };
        // A client's finished collection keeps its receipt until the client
        // acknowledges it.
        let unacknowledged = accept_client(1).unwrap();
        namespace
            .record_operation_result(&unacknowledged.id, Ok(serde_json::json!({})), false)
            .unwrap();
        // Two held builds fill the shared queue and, with it, the receipt limit.
        let builds: Vec<_> = ["build-0", "build-1"]
            .into_iter()
            .map(|token| {
                namespace
                    .accept_system_operation(
                        Token::parse(token).unwrap(),
                        "build",
                        serde_json::json!({}),
                    )
                    .unwrap()
            })
            .collect();
        let _held: Vec<_> = builds
            .iter()
            .map(|build| namespace.hold_operation(&build.id).unwrap())
            .collect();
        let protected: Vec<_> = builds.iter().map(|build| build.id.clone()).collect();
        // Client collections take the plain limits, so they cannot occupy the
        // scheduler's reserve.
        let error = accept_client(2).unwrap_err();
        assert_eq!(error.reason_code, "operation-receipt-limit", "{error:?}");
        for pass in 0..3 {
            let collection = namespace
                .accept_system_operation(
                    Token::parse(format!("collection-{pass}")).unwrap(),
                    "collection",
                    serde_json::to_value(&request).unwrap(),
                )
                .unwrap_or_else(|error| panic!("pass {pass} was refused: {error:?}"));
            let progress = namespace.collect_pass(&collection.id, &request).unwrap();
            assert_eq!(progress.errors, 0, "{progress:?}");
            // The scheduler reads a finished pass before it stops protecting it.
            namespace.operation(&collection.id).unwrap();
            namespace.acknowledge_system_operations(&protected).unwrap();
        }
        let retained = namespace.operation_for_token(&client(1)).unwrap();
        assert_eq!(
            retained.map(|operation| operation.id),
            Some(unacknowledged.id)
        );
    }

    #[test]
    fn passes_that_finish_beside_a_long_build_do_not_fill_the_receipt_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 1;
        policy.work.max_receipts = 5;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        // A running build keeps the acknowledgement watermark below its receipt.
        let build = namespace
            .accept_system_operation(
                Token::parse("build").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let _running = namespace.hold_operation(&build.id).unwrap();
        let policy = namespace.policy().unwrap();
        let request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        // A finished job whose reservation awaits recovery keeps its receipt.
        let reserved = namespace
            .accept_system_operation(
                Token::parse("reserved").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let _permit = namespace
            .reserve(
                &reserved.id,
                None,
                WorkRequest {
                    allocation_version: request.allocation_version,
                    staging_bytes: 4096,
                    private_bytes: 4096,
                    slots: 1,
                },
            )
            .unwrap();
        namespace
            .record_operation_result(&reserved.id, Ok(serde_json::json!({})), false)
            .unwrap();
        // The scheduler acknowledges on every tick, so many times per pass.
        // With one receipt to a page, eight calls visit each of the at most
        // seven receipts (the limit plus the collection reserve) once, from
        // wherever the scan resumes.
        let acknowledge = |protected: &[Id]| {
            for _ in 0..8 {
                namespace.acknowledge_system_operations(protected).unwrap();
            }
        };
        let mut read = None;
        let mut last = None;
        for pass in 0..5 {
            let collection = namespace
                .accept_system_operation(
                    Token::parse(format!("collection-{pass}")).unwrap(),
                    "collection",
                    serde_json::to_value(&request).unwrap(),
                )
                .unwrap_or_else(|error| panic!("pass {pass} was refused: {error:?}"));
            let progress = namespace.collect_pass(&collection.id, &request).unwrap();
            assert_eq!(progress.errors, 0, "{progress:?}");
            if read.is_none() {
                read = Some((
                    collection.id.clone(),
                    namespace.hold_operation(&collection.id).unwrap(),
                ));
            }
            // The scheduler protects queued jobs and the pass it has not read.
            acknowledge(&[build.id.clone(), collection.id.clone()]);
            last = Some(collection.id);
        }
        let (read, _reader) = read.unwrap();
        let last = last.unwrap();
        namespace
            .accept_system_operation(
                Token::parse("build-late").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        namespace
            .acknowledge_system_operations(&[build.id.clone(), last.clone()])
            .unwrap();
        for kept in [&build.id, &reserved.id, &read, &last] {
            namespace.operation(kept).unwrap();
        }
    }

    #[test]
    fn finished_receipts_behind_a_long_build_are_pruned_a_page_at_a_time() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 2;
        policy.work.max_receipts = 64;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let build = namespace
            .accept_system_operation(
                Token::parse("build").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let _running = namespace.hold_operation(&build.id).unwrap();
        let finished: Vec<_> = (0..9)
            .map(|index| {
                let operation = namespace
                    .accept_system_operation(
                        Token::parse(format!("finished-{index}")).unwrap(),
                        "build",
                        serde_json::json!({}),
                    )
                    .unwrap();
                namespace
                    .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
                    .unwrap();
                operation.id
            })
            .collect();
        // Held receipts count against a page, and the next call resumes past
        // them rather than examining them again.
        let reader = namespace.hold_operation(&finished[0]).unwrap();
        let protected = [build.id.clone(), finished[1].clone()];
        let pruned = |ids: &[Id]| {
            ids.iter()
                .filter(|id| {
                    namespace
                        .operation(id)
                        .is_err_and(|error| error.reason_code == "operation-receipt-unavailable")
                })
                .count()
        };
        // Five are past the newest two; each call examines at most a page and
        // reports more only when it retired a full one.
        for (page, expected, full) in [
            (1, 0, false),
            (2, 1, false),
            (3, 3, true),
            (4, 5, true),
            (5, 5, false),
        ] {
            assert_eq!(
                namespace.acknowledge_system_operations(&protected).unwrap(),
                full,
                "page {page}"
            );
            assert_eq!(pruned(&finished), expected, "page {page}");
        }
        // The scan starts over once it reaches the end, so receipts released
        // after it passed them still retire.
        drop(reader);
        for _ in 0..2 {
            namespace
                .acknowledge_system_operations(std::slice::from_ref(&build.id))
                .unwrap();
        }
        assert_eq!(pruned(&finished), 7);
        for kept in [&build.id, &finished[7], &finished[8]] {
            namespace.operation(kept).unwrap();
        }
    }

    #[test]
    fn finished_internal_receipts_retire_early_once_admission_reaches_the_receipt_limit() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 16;
        policy.work.max_receipts = 2;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let accept = |token: &str| {
            namespace.accept_system_operation(
                Token::parse(token).unwrap(),
                "build",
                serde_json::json!({}),
            )
        };
        // Finished builds and reconciliations are kept a page behind the
        // newest receipt, which here is more than the limit allows.
        for token in ["build-0", "build-1"] {
            let operation = accept(token).unwrap();
            namespace
                .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
                .unwrap();
        }
        let error = accept("build-2").unwrap_err();
        assert_eq!(error.reason_code, "operation-receipt-limit", "{error:?}");
        namespace.acknowledge_system_operations(&[]).unwrap();
        accept("build-2").unwrap();
    }

    #[test]
    fn a_page_a_busy_catalog_kept_from_pruning_is_examined_again() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 2;
        policy.work.max_receipts = 64;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let accept = |token: &str| {
            namespace
                .accept_system_operation(
                    Token::parse(token).unwrap(),
                    "build",
                    serde_json::json!({}),
                )
                .unwrap()
        };
        let build = accept("build");
        let _running = namespace.hold_operation(&build.id).unwrap();
        let finished: Vec<_> = (0..4)
            .map(|index| {
                let operation = accept(&format!("finished-{index}"));
                namespace
                    .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
                    .unwrap();
                operation.id
            })
            .collect();
        let pruned = |id: &Id| {
            namespace
                .operation(id)
                .is_err_and(|error| error.reason_code == "operation-receipt-unavailable")
        };
        let protected = std::slice::from_ref(&build.id);
        // The first page holds the running build and the oldest finished
        // receipt; another writer keeps its deletion from committing.
        let writer = super::super::catalog::connect(&namespace.directory, false).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        assert!(!namespace.acknowledge_system_operations(protected).unwrap());
        writer.execute_batch("ROLLBACK").unwrap();
        drop(writer);
        assert!(!pruned(&finished[0]));
        namespace.acknowledge_system_operations(protected).unwrap();
        assert!(pruned(&finished[0]));
        assert!(!pruned(&finished[1]));
    }

    #[test]
    fn a_consumed_pass_retires_by_id_only_under_receipt_pressure_without_readers() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 16;
        policy.work.max_receipts = 2;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let accept = |token: &str| {
            namespace.accept_system_operation(
                Token::parse(token).unwrap(),
                "build",
                serde_json::json!({}),
            )
        };
        let finish = |id: &Id| {
            namespace
                .record_operation_result(id, Ok(serde_json::json!({})), false)
                .unwrap();
        };
        let present = |id: &Id| namespace.operation(id).is_ok();
        // Below the limit the newest receipts stay.
        let first = accept("pass-0").unwrap();
        finish(&first.id);
        assert!(!namespace.retire_system_operation(&first.id).unwrap());
        assert!(present(&first.id));
        // This admission reaches the limit, so the consumed pass retires once
        // nothing reads it, and its continuation is admitted at once.
        let second = accept("pass-1").unwrap();
        finish(&second.id);
        let reader = namespace.hold_operation(&second.id).unwrap();
        assert!(!namespace.retire_system_operation(&second.id).unwrap());
        assert!(present(&second.id));
        drop(reader);
        assert!(namespace.retire_system_operation(&second.id).unwrap());
        assert!(!present(&second.id));
        let third = accept("pass-2").unwrap();
        // A pass that has not finished stays.
        assert!(!namespace.retire_system_operation(&third.id).unwrap());
        assert!(present(&third.id));
    }

    #[test]
    fn a_replayed_finished_receipt_is_held_before_retirement_can_reach_it() {
        use std::time::{Duration, Instant};
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.max_receipts = 2;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let finished = |token: &str| {
            let operation = namespace
                .accept_system_operation(
                    Token::parse(token).unwrap(),
                    "build",
                    serde_json::json!({}),
                )
                .unwrap();
            namespace
                .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
                .unwrap();
            operation.id
        };
        // The second admission reaches the limit, so the finished first
        // receipt retires as soon as nothing reads it.
        let replayed = finished("legacy-attach");
        finished("other");
        let (held, retired) = std::thread::scope(|scope| {
            let serial = namespace.system_operations.lock().unwrap();
            let namespace = &namespace;
            let worker = scope.spawn(move || {
                namespace.accept_held_system_operation(
                    Token::parse("legacy-attach").unwrap(),
                    "build",
                    serde_json::json!({}),
                )
            });
            // Parked before its replay lookup, the acceptance already owns
            // the registry every receipt deletion takes.
            let deadline = Instant::now() + Duration::from_secs(10);
            while namespace.operation_readers.try_lock().is_ok() {
                assert!(
                    Instant::now() < deadline,
                    "acceptance did not hold the reader registry through its lookup"
                );
                std::thread::sleep(Duration::from_millis(1));
            }
            let id = &replayed;
            let retirement = scope.spawn(move || namespace.retire_system_operation(id));
            drop(serial);
            (worker.join().unwrap(), retirement.join().unwrap())
        });
        let (operation, _receipt) = held.unwrap();
        assert_eq!(operation.id, replayed);
        assert_eq!(operation.state, OperationState::Completed);
        assert!(!retired.unwrap());
        assert!(namespace.operation(&replayed).is_ok());
    }

    #[test]
    fn pruning_keeps_the_newest_receipts_after_out_of_order_retirement() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.work.page_objects = 3;
        policy.work.max_receipts = 5;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let finished = |token: &str| {
            let operation = namespace
                .accept_system_operation(
                    Token::parse(token).unwrap(),
                    "build",
                    serde_json::json!({}),
                )
                .unwrap();
            namespace
                .record_operation_result(&operation.id, Ok(serde_json::json!({})), false)
                .unwrap();
            operation.id
        };
        let present = |id: &Id| namespace.operation(id).is_ok();
        // The fifth admission reaches the limit, and the middle receipts
        // retire by ID, leaving sequences 1 and 5.
        let receipts: Vec<_> = (0..5)
            .map(|index| finished(&format!("pass-{index}")))
            .collect();
        for id in &receipts[1..4] {
            assert!(namespace.retire_system_operation(id).unwrap());
        }
        // Admitted below the limit, sequence 6 clears the pressure, and
        // sequences 1, 5 and 6 are the newest three.
        let sixth = finished("pass-5");
        namespace.acknowledge_system_operations(&[]).unwrap();
        for id in [&receipts[0], &receipts[4], &sixth] {
            assert!(present(id));
        }
        // A fourth receipt puts sequence 1 outside them.
        let seventh = finished("pass-6");
        namespace.acknowledge_system_operations(&[]).unwrap();
        assert!(!present(&receipts[0]));
        for id in [&receipts[4], &sixth, &seventh] {
            assert!(present(id));
        }
    }

    #[test]
    fn acknowledgement_keeps_a_finished_receipt_that_still_holds_a_reference() {
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        namespace.activate().unwrap();
        let target = payload(&namespace, "target", b"target", ObjectState::Published).0;
        let migration = namespace
            .accept_system_operation(
                Token::parse("migration").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        namespace
            .record_operation_result(&migration.id, Ok(serde_json::json!({})), false)
            .unwrap();
        // A migration that failed to clear its reference leaves it behind on
        // its finished receipt.
        namespace
            .transaction(|transaction| {
                Namespace::add_reference(
                    transaction,
                    &Id::new()?,
                    crate::managed::ReferenceKind::Migration,
                    migration.id.as_str(),
                    &target.id,
                    None,
                )
            })
            .unwrap();
        let acknowledge =
            || namespace.acknowledge_operations(&migration.token.scope, migration.token.sequence);
        let error = acknowledge().unwrap_err();
        assert_eq!(
            error.reason_code, "operation-still-protects-preparation",
            "{error:?}"
        );
        assert!(namespace.operation(&migration.id).is_ok());
        namespace
            .transaction(|transaction| {
                transaction.execute(
                    "DELETE FROM refs WHERE source_id=?1",
                    [migration.id.as_str()],
                )?;
                Ok(())
            })
            .unwrap();
        assert_eq!(acknowledge().unwrap(), migration.token.sequence);
        assert!(
            namespace
                .operation(&migration.id)
                .is_err_and(|error| error.reason_code == "operation-receipt-unavailable")
        );
    }

    #[test]
    fn the_receipt_reference_check_finds_preparing_objects_through_the_operation_index() {
        let temp = tempfile::tempdir().unwrap();
        let namespace = Namespace::initialize_identity(
            &"a".repeat(64),
            temp.path(),
            crate::managed::policy::fixture_policy(),
        )
        .unwrap();
        let plan = namespace
            .read(|connection| {
                let mut statement = connection.prepare(&format!(
                    "EXPLAIN QUERY PLAN SELECT id FROM operations WHERE id=?1 AND {}",
                    crate::managed::management::referenced_operation()
                ))?;
                let details = statement
                    .query_map(["operation"], |row| row.get::<_, String>(3))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(details)
            })
            .unwrap();
        assert!(
            plan.iter()
                .any(|detail| detail.starts_with("SEARCH objects USING INDEX objects_operation")),
            "{plan:?}"
        );
    }

    #[test]
    fn a_pass_saving_after_recovery_keeps_the_recovered_error() {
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
                Token::parse("cancelled-collection").unwrap(),
                "collection",
                serde_json::json!({}),
            )
            .unwrap();
        // The pass saw the cancellation while resolving protected roots and
        // has not reserved yet, so recovery resolves the receipt first.
        namespace.cancel_operation(&operation.id).unwrap();
        let recovered = namespace
            .recover_pass(Some(crate::managed::RecoveryCursor {
                phase: 4,
                ..Default::default()
            }))
            .unwrap();
        assert_eq!(recovered.operations_recovered, 1, "{recovered:?}");

        let mut progress = CollectionProgress {
            cancelled: true,
            ..CollectionProgress::default()
        };
        let error = namespace
            .save_collection_progress(&operation.id, &mut progress, true)
            .unwrap_err();
        assert_eq!(error.reason_code, "interrupted-operation", "{error:?}");
        let receipt = namespace.operation(&operation.id).unwrap();
        assert_eq!(receipt.state, OperationState::Cancelled);
        assert!(receipt.result.is_none(), "{:?}", receipt.result);
        assert_eq!(
            receipt.error.as_ref().unwrap()["reason_code"],
            "interrupted-operation"
        );
    }

    #[test]
    fn a_reader_pin_pauses_on_the_retained_proof_instead_of_discarding_it() {
        let (_temp, namespace, object, _path) = authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        retain_proofs_for_a_day(&namespace, None);
        let (request, _) = cached_prefix(&namespace, "prefix");
        let pin = super::super::lifetime::ObjectGuard::acquire(
            &namespace.header().namespace,
            &namespace.directory,
            &namespace.guards,
            &namespace.objects,
            &object.id,
            object.guard_identity.as_ref().unwrap(),
        )
        .unwrap();
        let pinned = request_pass(&namespace, &request, "pinned");
        assert_eq!(pinned.errors, 0, "{pinned:?}");
        assert_eq!(pinned.skipped, 1, "{pinned:?}");
        assert_eq!(pinned.details[0].reasons, ["object-readers-active"]);
        assert!(pinned.verification_context_retained, "{pinned:?}");
        assert_eq!(
            pinned
                .next
                .as_ref()
                .and_then(|cursor| cursor.current.as_ref()),
            Some(&object.id)
        );
        assert_eq!(verified_prefix_bytes(&namespace), 4096);

        drop(pin);
        let resumed = request_pass(
            &namespace,
            &CollectionRequest {
                cursor: pinned.next,
                ..request
            },
            "resume",
        );
        assert_eq!(resumed.errors, 0, "{resumed:?}");
        assert_eq!(resumed.verification_restarts, 0, "{resumed:?}");
        assert_eq!(verified_prefix_bytes(&namespace), 8192);
    }

    #[test]
    fn a_retained_proof_leaves_another_published_object_published() {
        let (_temp, namespace, retained, _path) =
            authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        let (other, other_path) = payload(
            &namespace,
            "published-input",
            &[b'b'; 4096],
            ObjectState::Published,
        );
        // Under a target this large a published build stage is still eligible.
        retain_proofs_for_a_day(
            &namespace,
            Some(Retention::Bounded {
                target_bytes: 1 << 40,
            }),
        );
        let (request, _) = cached_prefix(&namespace, "prefix");
        let paused = request.cursor.clone().unwrap();
        assert_eq!(paused.current.as_ref(), Some(&retained.id));
        let competing = request_pass(
            &namespace,
            &CollectionRequest {
                bounds: CollectionBounds::from_policy(
                    &namespace.policy().unwrap().policy.collection,
                ),
                cursor: Some(CollectionCursor {
                    current: Some(other.id.clone()),
                    current_use: Some(namespace.object(&other.id).unwrap().use_sequence),
                    ..paused
                }),
                ..request
            },
            "competing",
        );
        assert_eq!(competing.errors, 0, "{competing:?}");
        assert_eq!(competing.retired, 0, "{competing:?}");
        assert_eq!(competing.details[0].object, other.id);
        assert_eq!(competing.details[0].reasons, ["member-verifier-retained"]);
        assert_eq!(
            namespace.object(&other.id).unwrap().state,
            ObjectState::Published
        );
        assert!(other_path.exists());
        assert_eq!(verified_prefix_bytes(&namespace), 4096);
    }

    #[test]
    fn policy_and_allocation_versions_restart_cached_prefix_authentication() {
        for policy_change in [false, true] {
            let (_temp, namespace, _object, _path) =
                authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
            cached_prefix(&namespace, "initial");
            let inspection = {
                let active = namespace.active_verification().unwrap();
                active
                    .context
                    .as_ref()
                    .unwrap()
                    .native
                    .file
                    .try_clone()
                    .unwrap()
            };
            if policy_change {
                let policy = namespace.policy().unwrap();
                namespace
                    .update_policy(policy.version, policy.policy)
                    .unwrap();
            } else {
                let allocation = namespace.allocation().unwrap();
                namespace
                    .update_allocation(allocation.version, allocation)
                    .unwrap();
            }
            let (_, restarts) = cached_prefix(&namespace, "after-version-change");
            assert_eq!(restarts, 1);
            drop(inspection);
        }
    }

    fn elapse_verification_idle_time(namespace: &Namespace, elapsed: Duration) {
        let mut active = namespace.active_verification().unwrap();
        let expires = &mut active.context.as_mut().unwrap().expires;
        *expires -= elapsed.min(expires.saturating_duration_since(Instant::now()));
    }

    #[test]
    fn expiration_releases_cached_native_resources_and_restarts_at_the_first_byte() {
        let (_temp, namespace, _object, path) = authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        cached_prefix(&namespace, "initial");
        elapse_verification_idle_time(&namespace, Duration::MAX);
        namespace.expire_cursors().unwrap();
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["state"],
            "empty"
        );
        assert_eq!(
            namespace
                .work_usage()
                .unwrap()
                .memory
                .retained_private_estimate_bytes,
            0
        );
        drop(File::options().write(true).open(&path).unwrap());
        cached_prefix(&namespace, "after-expiry");
    }

    // macOS intentionally drops the native proof on each truncation.
    #[cfg(any(windows, target_os = "linux"))]
    #[test]
    fn active_truncation_outlives_the_original_verification_deadline() {
        const BLOCK: usize = crate::managed::authentication::BLOCK_BYTES;
        let payload = [b'a'; 4 * BLOCK];
        let (_temp, namespace, _object, path) = authenticated_fixture(&payload);
        let mut policy = namespace.policy().unwrap();
        policy.policy.work.cursor_lifetime_ms = 24 * 60 * 60 * 1000;
        policy.policy.collection.max_duration_ms = policy.policy.work.operation_timeout_ms;
        let lifetime = Duration::from_millis(policy.policy.work.cursor_lifetime_ms);
        let policy = namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        let (mut request, _) = cached_prefix(&namespace, "prefix");
        request.bounds.max_duration_ms = policy.policy.collection.max_duration_ms;
        let mut reclaimed = 0;
        for sequence in 0..(2 * payload.len() / BLOCK) {
            let progress = request_pass(&namespace, &request, &format!("truncate-{sequence}"));
            assert_eq!(progress.errors, 0, "{progress:?}");
            if reclaimed > 0 {
                assert_eq!(
                    progress.verification_bytes, 0,
                    "an actively shrinking member was reverified: {progress:?}"
                );
            }
            reclaimed += progress.logical_bytes_reclaimed;
            if reclaimed == payload.len() as u64 {
                break;
            }
            request.cursor = Some(progress.next.expect("payload still pending"));
            if progress.logical_bytes_reclaimed > 0 {
                // Two gaps exceed the original lifetime, but neither gap is idle long enough.
                elapse_verification_idle_time(&namespace, lifetime / 3 * 2);
                namespace.expire_cursors().unwrap();
            }
        }
        assert_eq!(reclaimed, payload.len() as u64);
        assert!(!path.exists());
    }

    #[test]
    fn idle_shutdown_discards_cached_proof_but_an_active_verifier_keeps_admission_open() {
        let (_temp, namespace, _object, path) = authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        cached_prefix(&namespace, "initial");
        let active = namespace.active_verification().unwrap();
        let busy = namespace
            .stop_if_idle(crate::managed::ExternalWork::default())
            .unwrap();
        assert!(!busy.stopping);
        assert!(busy.verification_active);
        assert!(!namespace.stop_is_committed().unwrap());
        drop(active);
        let idle = namespace
            .stop_if_idle(crate::managed::ExternalWork::default())
            .unwrap();
        assert!(idle.stopping, "{idle:?}");
        assert!(!idle.verification_active);
        assert!(namespace.stop_is_committed().unwrap());
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["state"],
            "empty"
        );
        assert_eq!(
            namespace
                .work_usage()
                .unwrap()
                .memory
                .retained_private_estimate_bytes,
            0
        );
        drop(File::options().write(true).open(&path).unwrap());
    }

    #[test]
    fn busy_idle_probe_preserves_cached_proof_for_external_work() {
        let (temp, namespace, _object, path) = authenticated_fixture(&vec![b'a'; 128 * 1024 + 17]);
        let (request, _) = cached_prefix(&namespace, "before-busy-probe");
        let retained = namespace
            .work_usage()
            .unwrap()
            .memory
            .retained_private_estimate_bytes;
        let busy = namespace
            .stop_if_idle(crate::managed::ExternalWork {
                queries: 1,
                ..Default::default()
            })
            .unwrap();
        assert!(!busy.stopping, "{busy:?}");
        assert!(!busy.verification_active);
        assert!(!namespace.stop_is_committed().unwrap());
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            4096,
            "a refused idle probe must not discard bounded collection progress"
        );
        assert_eq!(
            namespace
                .work_usage()
                .unwrap()
                .memory
                .retained_private_estimate_bytes,
            retained
        );
        let progress = request_pass(&namespace, &request, "after-busy-probe");
        assert_eq!(progress.errors, 0, "{progress:?}");
        assert_eq!(progress.verification_bytes, 4096);
        assert_eq!(progress.verification_restarts, 0);
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
            8192
        );
        assert!(namespace.stop_if_idle(Default::default()).unwrap().stopping);
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["state"],
            "empty"
        );
        drop(File::options().write(true).open(&path).unwrap());
        drop(namespace);
        temp.close().unwrap();
    }

    /// Runs `test` alone in a child test process and returns whether the caller
    /// is that child. Concurrent tests that fork would otherwise briefly retain
    /// inherited descriptors and perturb Linux lease acquisition.
    #[cfg(target_os = "linux")]
    fn isolated_lease_fixture(test: &str) -> bool {
        const VARIABLE: &str = "TGREP_NATIVE_LEASE_FIXTURE";
        if std::env::var_os(VARIABLE).is_some() {
            return true;
        }
        use crate::managed::process::{Control, PipedProcess};
        let name = format!("managed::collection::tests::{test}");
        let mut command = std::process::Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", &name, "--nocapture", "--test-threads=1"])
            .env(VARIABLE, "1");
        let mut child = PipedProcess::spawn(&mut command, Control::bootstrap(), false).unwrap();
        let output = child.read_output(64 * 1024).unwrap();
        let (status, diagnostics) = child.finish().unwrap();
        let output = String::from_utf8_lossy(&output);
        assert!(status.success(), "{diagnostics}\n{output}");
        assert!(
            output.contains("test result: ok. 1 passed"),
            "{name} did not run\n{output}"
        );
        false
    }

    /// Opens like an on-access scanner. A non-blocking open breaks a live lease
    /// without waiting for the holder to release it.
    #[cfg(target_os = "linux")]
    fn foreign_read(path: &std::path::Path) -> std::io::Result<File> {
        use std::os::unix::fs::OpenOptionsExt;
        File::options()
            .read(true)
            .custom_flags(libc::O_NONBLOCK)
            .open(path)
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreign_reader_breaks_the_cached_lease_and_collection_fails_closed() {
        if !isolated_lease_fixture(
            "foreign_reader_breaks_the_cached_lease_and_collection_fails_closed",
        ) {
            return;
        }
        let original = vec![b'a'; 8193];
        let (temp, namespace, object, path) = authenticated_fixture(&original);
        let (request, _) = cached_prefix(&namespace, "before-foreign-reader");
        let refused = foreign_read(&path).unwrap_err();
        assert_eq!(
            refused.raw_os_error(),
            Some(libc::EWOULDBLOCK),
            "the cached proof did not hold an exclusive lease"
        );
        let progress = request_pass(&namespace, &request, "after-foreign-reader");
        assert_eq!(progress.errors, 1, "{progress:?}");
        assert_eq!(progress.skipped, 1);
        assert_eq!(progress.removed, 0);
        assert_eq!(progress.verification_bytes, 0);
        assert!(!progress.verification_context_retained);
        assert_eq!(
            progress.logical_bytes_reclaimed + progress.recovered_logical_bytes,
            0
        );
        assert_eq!(
            progress.details[0].reasons,
            ["member-verification-invalidated"]
        );
        let error = progress.details[0].error.as_ref().unwrap();
        assert_eq!(error["category"], "stale-identity");
        assert_eq!(
            error["detail"],
            "the exclusive file lease was broken or revoked"
        );
        assert_eq!(
            namespace.verification_diagnostics().unwrap()["state"],
            "empty"
        );
        let mut retained = Vec::new();
        std::io::Read::read_to_end(&mut foreign_read(&path).unwrap(), &mut retained).unwrap();
        assert_eq!(retained, original);
        let recovered = pass(&namespace, "after-foreign-reader-closed");
        assert_eq!(recovered.errors, 0, "{recovered:?}");
        assert_eq!(recovered.removed, 1);
        assert_eq!(recovered.logical_bytes_reclaimed, object.logical_bytes);
        assert!(!path.exists());
        drop(namespace);
        temp.close().unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn foreign_reader_at_lease_acquisition_keeps_collection_busy_and_retryable() {
        if !isolated_lease_fixture(
            "foreign_reader_at_lease_acquisition_keeps_collection_busy_and_retryable",
        ) {
            return;
        }
        let (temp, namespace, object, path) = authenticated_fixture(&[b'a'; 4096]);
        let reader = foreign_read(&path).unwrap();
        let progress = pass(&namespace, "foreign-reader-open");
        assert_eq!(progress.errors, 1, "{progress:?}");
        assert_eq!(progress.skipped, 1);
        assert_eq!(progress.removed, 0);
        assert_eq!(progress.verification_bytes, 0);
        assert_eq!(
            progress.logical_bytes_reclaimed + progress.recovered_logical_bytes,
            0
        );
        assert_eq!(
            progress.details[0].reasons,
            ["member-writer-or-mapping-active"]
        );
        let error = progress.details[0].error.as_ref().unwrap();
        assert_eq!(error["category"], "busy");
        assert_eq!(error["retryable"], true);
        assert!(path.exists());
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::PendingDeletion
        );
        drop(reader);
        let recovered = pass(&namespace, "foreign-reader-closed");
        assert_eq!(recovered.errors, 0, "{recovered:?}");
        assert_eq!(recovered.removed, 1);
        assert_eq!(recovered.logical_bytes_reclaimed, object.logical_bytes);
        assert!(!path.exists());
        drop(namespace);
        temp.close().unwrap();
    }

    #[test]
    fn busy_idle_probes_preserve_staging_reclamation_and_storage_admission() {
        use crate::managed::OwnerGuard;

        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.retention = crate::managed::policy::Retention::Bounded {
            target_bytes: 8 * MIB,
        };
        policy.work.workers = 1;
        policy.work.staging_bytes = 8 * MIB;
        // The warm-admission operation spans the whole collection loop below,
        // which can exceed the fixture's 30 s budget on a loaded host.
        policy.work.operation_timeout_ms = 600_000;
        policy.collection.checkpoint_grace_ms = 3_600_000;
        policy.collection.generation_grace_ms = 86_400_000;
        policy.collection.max_duration_ms = 200;
        policy.collection.max_pages = 16;
        policy.collection.max_delete_bytes = 16 * MIB;
        policy.collection.chunk_bytes = 65_536;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let mut allocation = namespace.allocation().unwrap();
        allocation.storage_bytes = Some(16 * MIB);
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let prepared = namespace.prepare_owner().unwrap();
        let owner = OwnerGuard::claim(prepared.claim).unwrap();
        namespace.register_owner(owner.registration()).unwrap();
        let request = WorkRequest {
            allocation_version: allocation.version,
            staging_bytes: 8 * MIB,
            private_bytes: 8 * MIB,
            slots: 1,
        };
        let mut generations = Vec::new();
        let mut stages = Vec::new();
        // macOS re-verifies the remainder after each truncation. Keep the same
        // bounds and admission pressure by moving bytes into pinned generations.
        let (generation_bytes, stage_sizes) = if cfg!(target_os = "macos") {
            (5 * MIB / 2, [3 * MIB / 4, MIB / 2])
        } else {
            (2 * MIB, [3 * MIB, 2 * MIB])
        };
        for (index, stage_bytes) in stage_sizes.into_iter().enumerate() {
            let operation = namespace
                .accept_system_operation(
                    Token::parse(format!("spill-build-{index}")).unwrap(),
                    "build",
                    serde_json::json!({}),
                )
                .unwrap();
            let permit = namespace
                .reserve(
                    &operation.id,
                    Some(&owner.registration().owner),
                    request.clone(),
                )
                .unwrap();
            for (kind, bytes) in [
                (ObjectKind::Generation, generation_bytes),
                (ObjectKind::BuildStage, stage_bytes),
            ] {
                let (object, pin) = namespace.create_object(kind, None, &permit).unwrap();
                let mut writer = crate::managed::work::ChargedWriter::new(
                    Arc::clone(&pin),
                    "payload.bin",
                    Arc::clone(&permit),
                )
                .unwrap();
                writer.write_all(&vec![b'a'; bytes as usize]).unwrap();
                writer.sync_all().unwrap();
                drop(writer);
                if kind == ObjectKind::Generation {
                    namespace.publish_object(&object.id, None, None).unwrap();
                    generations.push(pin);
                } else {
                    stages.push(object.id);
                }
            }
            drop(permit);
            namespace
                .record_operation_result(&operation.id, Ok(serde_json::json!({})), true)
                .unwrap();
        }
        let before = namespace.work_usage().unwrap();
        assert_eq!(before.reservations, 0);
        let mut stage_bytes = 0;
        for id in &stages {
            let object = namespace.object(id).unwrap();
            assert_eq!(object.state, ObjectState::Preparing);
            assert!(namespace.eligibility(id).unwrap().eligible);
            stage_bytes += object.logical_bytes;
        }
        // Admission reclaims catalog WAL frames before refusing, so derive the
        // limit from the checkpointed footprint: the retained stages alone
        // must close admission and their reclamation alone must reopen it.
        assert!(namespace.truncate_catalog_wal().unwrap());
        let charged = namespace
            .work_usage()
            .unwrap()
            .storage
            .charged_overlap_logical_bytes;
        let storage_limit = charged + request.staging_bytes - stage_bytes / 2;
        let mut allocation = namespace.allocation().unwrap();
        allocation.storage_bytes = Some(storage_limit);
        let allocation = namespace
            .update_allocation(allocation.version, allocation)
            .unwrap();
        let request = WorkRequest {
            allocation_version: allocation.version,
            ..request
        };
        let attachment = namespace
            .accept_system_operation(
                Token::parse("warm-admission").unwrap(),
                "attach",
                serde_json::json!({}),
            )
            .unwrap();
        let error = namespace
            .reserve(&attachment.id, None, request.clone())
            .err()
            .expect("retained build stages must prevent the next staging reservation");
        assert_eq!(error.category, ErrorCategory::ResourcePressure);
        assert_eq!(error.reason_code, "namespace-storage-allocation");
        let mut collection = CollectionRequest {
            policy_version: namespace.policy().unwrap().version,
            allocation_version: allocation.version,
            bounds: CollectionBounds {
                max_duration_ms: 200,
                max_examined: 1,
                max_removed: 1,
                max_delete_bytes: 256 * 1024,
                max_pages: 4,
            },
            cursor: None,
            protect: Vec::new(),
        };
        let mut reclaimed = 0;
        let mut removed = 0;
        let mut busy_probes = 0;
        for sequence in 0..128 {
            let progress = request_pass(
                &namespace,
                &collection,
                &format!("spill-collection-{sequence}"),
            );
            assert_eq!(progress.errors, 0, "{progress:?}");
            assert!(progress.pages <= collection.bounds.max_pages);
            assert!(progress.examined <= collection.bounds.max_examined);
            assert!(progress.removed <= collection.bounds.max_removed);
            assert!(progress.verification_bytes <= collection.bounds.max_delete_bytes);
            assert!(progress.logical_bytes_reclaimed <= collection.bounds.max_delete_bytes);
            reclaimed += progress.logical_bytes_reclaimed + progress.recovered_logical_bytes;
            removed += progress.removed + progress.recovered_objects;
            if progress.verification_context_retained {
                if busy_probes == 0 {
                    assert_eq!(
                        namespace.object(&stages[0]).unwrap().state,
                        ObjectState::PendingDeletion
                    );
                    assert_eq!(
                        namespace.object(&stages[1]).unwrap().state,
                        ObjectState::Preparing
                    );
                }
                let prefix =
                    namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"].clone();
                let busy = namespace.stop_if_idle(Default::default()).unwrap();
                assert!(!busy.stopping, "{busy:?}");
                assert_eq!(busy.owners, 1);
                assert_eq!(busy.operations, 1, "{busy:?}");
                // The accepted attachment refuses the stop before admission
                // closes, so the probe leaves the pinned readers' lock alone.
                assert!(!busy.namespace_readers_or_work, "{busy:?}");
                assert_eq!(
                    namespace.verification_diagnostics().unwrap()["verified_prefix_bytes"],
                    prefix,
                    "busy owner/reader probes must preserve the selected stage's prefix"
                );
                busy_probes += 1;
            }
            collection.cursor = progress.next;
            if removed == 2 {
                break;
            }
        }
        assert!(busy_probes > 1);
        assert_eq!(
            removed, 2,
            "both completed build stages must finish collection"
        );
        assert_eq!(reclaimed, stage_bytes);
        assert_eq!(
            namespace.work_usage().unwrap().object_logical_bytes,
            before.object_logical_bytes - stage_bytes
        );
        for id in stages {
            assert_eq!(namespace.object(&id).unwrap().state, ObjectState::Removed);
            assert!(!namespace.path().join("objects").join(id.as_str()).exists());
        }
        let permit = namespace
            .reserve(&attachment.id, None, request.clone())
            .unwrap_or_else(|error| {
                panic!(
                    "reclamation must reopen admission without increasing the allocation: \
                     {error:?}; usage: {}",
                    serde_json::to_string(&namespace.work_usage().unwrap()).unwrap()
                )
            });
        assert_eq!(
            namespace.allocation().unwrap().storage_bytes,
            Some(storage_limit)
        );
        drop(permit);
        namespace
            .record_operation_result(&attachment.id, Ok(serde_json::json!({})), false)
            .unwrap();
        for pin in &generations {
            assert_eq!(
                namespace.object(&pin.id).unwrap().state,
                ObjectState::Published
            );
            let mut bytes = Vec::new();
            std::io::Read::read_to_end(
                &mut pin.directory.open_file("payload.bin", false).unwrap(),
                &mut bytes,
            )
            .unwrap();
            assert_eq!(bytes, vec![b'a'; generation_bytes as usize]);
        }
        drop(generations);
        namespace.release_owner(owner.registration()).unwrap();
        drop(owner);
        assert_eq!(namespace.work_usage().unwrap().reservations, 0);
        assert!(namespace.stop_if_idle(Default::default()).unwrap().stopping);
        let path = namespace.path().to_path_buf();
        let instance = namespace.instance().clone();
        drop(namespace);
        let restarted = Namespace::open(&path).unwrap();
        restarted.activate().unwrap();
        assert_ne!(*restarted.instance(), instance);
        assert_eq!(restarted.allocation().unwrap().version, allocation.version);
        assert_eq!(
            restarted.work_usage().unwrap().object_logical_bytes,
            before.object_logical_bytes - stage_bytes
        );
        let attachment = restarted
            .accept_system_operation(
                Token::parse("restarted-warm-admission").unwrap(),
                "attach",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = restarted
            .reserve(&attachment.id, None, request)
            .expect("reclaimed headroom must survive a native namespace restart");
        drop(permit);
        restarted
            .record_operation_result(&attachment.id, Ok(serde_json::json!({})), false)
            .unwrap();
        assert_eq!(restarted.work_usage().unwrap().reservations, 0);
        assert!(restarted.stop_if_idle(Default::default()).unwrap().stopping);
        drop(restarted);
        temp.close().unwrap();
    }

    #[test]
    fn cancellation_at_a_verified_page_discards_all_cached_proof_without_delete_credit() {
        for point in [
            Point::MemberVerificationPage,
            Point::MemberBeforeIo,
            Point::CollectionBeforeComplete,
        ] {
            let original = vec![b'a'; 128 * 1024 + 17];
            let (_temp, namespace, _object, path) = authenticated_fixture(&original);
            let (mut request, _) = cached_prefix(&namespace, "initial");
            if point == Point::MemberBeforeIo {
                request.bounds.max_delete_bytes = 256 * 1024;
                request.bounds.max_pages = 64;
            }
            let operation = namespace
                .accept_system_operation(
                    Token::parse("cancel-verifier").unwrap(),
                    "collection",
                    serde_json::to_value(&request).unwrap(),
                )
                .unwrap();
            let fault = namespace
                .install_test_fault(Specification {
                    point,
                    operation: Some(operation.id.clone()),
                    skip_hits: 0,
                    action: Action::Pause { timeout_ms: 10_000 },
                })
                .unwrap();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(|| namespace.collect_pass(&operation.id, &request));
                let deadline = Instant::now() + Duration::from_secs(5);
                let reached = loop {
                    if namespace.test_fault_status().unwrap().unwrap().stage
                        == crate::managed::faults::Stage::Waiting
                    {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                };
                let cancelled = namespace.cancel_operation(&operation.id);
                namespace.release_test_fault(&fault.ticket).unwrap();
                let result = worker.join().unwrap().unwrap();
                assert!(
                    reached,
                    "the {point:?} cancellation boundary was not exercised"
                );
                assert!(cancelled.unwrap().cancelled);
                result
            });
            assert!(result.cancelled, "{result:?}");
            assert_eq!(
                result.logical_bytes_reclaimed + result.recovered_logical_bytes,
                0
            );
            assert!(!result.verification_context_retained);
            assert_eq!(
                namespace.verification_diagnostics().unwrap()["state"],
                "empty"
            );
            assert_eq!(
                namespace
                    .work_usage()
                    .unwrap()
                    .memory
                    .retained_private_estimate_bytes,
                0
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
            let saved = namespace.operation(&operation.id).unwrap();
            assert_eq!(saved.state, OperationState::Cancelled);
            assert_eq!(saved.result, Some(serde_json::to_value(&result).unwrap()));
        }
    }

    #[test]
    fn a_collection_cancelled_before_it_runs_finishes_cancelled() {
        // Without protected roots the cancellation is first seen when the
        // verifier or the reservation is refused; with them, while the roots
        // resolve.
        for (protect, verifying) in [(false, false), (false, true), (true, false)] {
            let original = [b'a'; 8192];
            let (temp, namespace, _object, path) = authenticated_fixture(&original);
            let policy = namespace.policy().unwrap();
            let request = CollectionRequest {
                policy_version: policy.version,
                allocation_version: namespace.allocation().unwrap().version,
                bounds: CollectionBounds::from_policy(&policy.policy.collection),
                cursor: None,
                protect: if protect {
                    vec![temp.path().to_path_buf()]
                } else {
                    Vec::new()
                },
            };
            let operation = namespace
                .accept_system_operation(
                    Token::parse("cancelled-early").unwrap(),
                    "collection",
                    serde_json::to_value(&request).unwrap(),
                )
                .unwrap();
            assert!(namespace.cancel_operation(&operation.id).unwrap().cancelled);
            // Another traversal holds the verifier.
            let traversal = verifying.then(|| namespace.active_verification().unwrap());
            let result = namespace.collect_pass(&operation.id, &request).unwrap();
            drop(traversal);
            assert!(result.cancelled, "{result:?}");
            assert_eq!(result.examined, 0, "{result:?}");
            assert!(!result.verification_context_retained);
            let saved = namespace.operation(&operation.id).unwrap();
            assert_eq!(saved.state, OperationState::Cancelled);
            assert_eq!(saved.result, Some(serde_json::to_value(&result).unwrap()));
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn a_momentary_verification_observer_delays_rather_than_fails_a_pass() {
        let (_temp, namespace, _object, _path) = authenticated_fixture(&[b'a'; 8192]);
        let policy = namespace.policy().unwrap();
        let request = CollectionRequest {
            policy_version: policy.version,
            allocation_version: namespace.allocation().unwrap().version,
            bounds: CollectionBounds::from_policy(&policy.policy.collection),
            cursor: None,
            protect: Vec::new(),
        };
        let operation = namespace
            .accept_system_operation(
                Token::parse("observed-verifier").unwrap(),
                "collection",
                serde_json::to_value(&request).unwrap(),
            )
            .unwrap();
        let result = std::thread::scope(|scope| {
            // Another traversal makes the slot busy; an observer does not.
            let owner = namespace.active_verification().unwrap();
            let competing = namespace.active_verification().err().unwrap();
            assert_eq!(competing.reason_code, "member-verifier-active");
            assert!(namespace.try_active_verification().unwrap().is_none());
            drop(owner);
            // An inventory check claims the slot like a traversal, so a
            // traversal fails instead of waiting behind the check's I/O.
            let inventory = namespace.try_active_verification().unwrap().unwrap();
            assert!(
                namespace
                    .verifying
                    .load(std::sync::atomic::Ordering::Acquire)
            );
            let competing = namespace.active_verification().err().unwrap();
            assert_eq!(competing.reason_code, "member-verifier-active");
            drop(inventory);
            // Diagnostics and idle checks lock the cache like this, briefly.
            let observer = namespace.verification.lock().unwrap();
            let worker = scope.spawn(|| namespace.collect_pass(&operation.id, &request));
            while !namespace
                .verifying
                .load(std::sync::atomic::Ordering::Acquire)
                && !worker.is_finished()
            {
                std::thread::yield_now();
            }
            drop(observer);
            worker.join().unwrap()
        });
        let result = result.unwrap();
        assert_eq!(result.errors, 0, "{result:?}");
        assert_eq!(
            namespace.operation(&operation.id).unwrap().state,
            OperationState::Completed
        );
    }

    #[test]
    fn missing_or_corrupt_producer_rows_never_authorize_destructive_io() {
        for missing in [false, true] {
            let original = [b'a'; 8192];
            let (_temp, namespace, object, path) = authenticated_fixture(&original);
            namespace.transaction(|transaction| {
                transaction.execute(if missing {
                    "DELETE FROM member_seals WHERE object_id=?1 AND name='payload.bin' AND block_index=0"
                } else {
                    "UPDATE member_seals SET digest=zeroblob(32) WHERE object_id=?1 AND name='payload.bin' AND block_index=0"
                }, [object.id.as_str()])?;
                Ok(())
            }).unwrap();
            #[cfg(windows)]
            assert!(namespace.record_file(&object.id, "payload.bin").is_err());
            let result = pass(&namespace, "invalid-proof");
            assert_eq!(result.errors, 1, "{result:?}");
            assert_eq!(
                result.logical_bytes_reclaimed + result.recovered_logical_bytes,
                0
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[test]
    fn ownership_mutation_at_verified_page_and_final_validation_barriers_has_zero_credit() {
        for point in [Point::MemberVerificationPage, Point::MemberBeforeIo] {
            let original = vec![b'a'; 96 * 1024];
            let (_temp, namespace, _object, path) = authenticated_fixture(&original);
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            let mut changed = permissions.clone();
            changed.set_readonly(true);
            let fault = namespace
                .install_test_fault(Specification {
                    point,
                    operation: None,
                    skip_hits: 0,
                    action: Action::Pause { timeout_ms: 10_000 },
                })
                .unwrap();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(|| pass(&namespace, "ownership-barrier"));
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut reached = false;
                while Instant::now() < deadline {
                    if namespace.test_fault_status().unwrap().unwrap().stage
                        == crate::managed::faults::Stage::Waiting
                    {
                        reached = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let mutation = std::fs::set_permissions(&path, changed);
                namespace.release_test_fault(&fault.ticket).unwrap();
                let result = worker.join().unwrap();
                assert!(
                    reached,
                    "required native validation boundary was not exercised"
                );
                mutation.unwrap();
                result
            });
            std::fs::set_permissions(&path, permissions).unwrap();
            assert_eq!(result.errors, 1, "{point:?}: {result:?}");
            assert_eq!(
                result.logical_bytes_reclaimed + result.recovered_logical_bytes,
                0
            );
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[cfg(windows)]
    #[test]
    fn payload_rewrite_with_all_basic_timestamps_restored_is_not_authenticated() {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            FILE_BASIC_INFO, FileBasicInfo, GetFileInformationByHandleEx,
            SetFileInformationByHandle,
        };
        let original = [b'a'; 8192];
        let (_temp, namespace, object, path) = authenticated_fixture(&original);
        let mut file = File::options().read(true).write(true).open(&path).unwrap();
        let mut before: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the owned fixture handle and matching native output structure.
        assert_ne!(
            unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&mut before as *mut FILE_BASIC_INFO).cast(),
                    std::mem::size_of_val(&before) as u32,
                )
            },
            0
        );
        file.write_all(&[b'b'; 8192]).unwrap();
        file.sync_all().unwrap();
        // SAFETY: restore only this disposable fixture's previously observed basic information.
        assert_ne!(
            unsafe {
                SetFileInformationByHandle(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&before as *const FILE_BASIC_INFO).cast(),
                    std::mem::size_of_val(&before) as u32,
                )
            },
            0
        );
        drop(file);
        let file = File::open(&path).unwrap();
        let mut after: FILE_BASIC_INFO = unsafe { std::mem::zeroed() };
        // SAFETY: the owned fixture handle and matching native output structure.
        assert_ne!(
            unsafe {
                GetFileInformationByHandleEx(
                    file.as_raw_handle(),
                    FileBasicInfo,
                    (&mut after as *mut FILE_BASIC_INFO).cast(),
                    std::mem::size_of_val(&after) as u32,
                )
            },
            0
        );
        assert_eq!(
            [
                after.CreationTime,
                after.LastAccessTime,
                after.LastWriteTime,
                after.ChangeTime,
                i64::from(after.FileAttributes)
            ],
            [
                before.CreationTime,
                before.LastAccessTime,
                before.LastWriteTime,
                before.ChangeTime,
                i64::from(before.FileAttributes)
            ]
        );
        drop(file);
        let error = namespace
            .record_file(&object.id, "payload.bin")
            .unwrap_err();
        assert_eq!(error.reason_code, "member-modified");
        assert_eq!(error.committed_state, CommitState::NotCommitted);
        let result = pass(&namespace, "restored-all-timestamps");
        assert_eq!(result.errors, 1, "{result:?}");
        assert_eq!(
            result.logical_bytes_reclaimed + result.recovered_logical_bytes,
            0
        );
        assert_eq!(std::fs::read(&path).unwrap(), [b'b'; 8192]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_detects_late_prefix_writes_before_validation_and_after_own_io() {
        for (point, skip_hits) in [
            (Point::MemberVerificationPage, 1),
            (Point::MemberBeforeIo, 0),
            (Point::MemberAfterIo, 0),
        ] {
            let original = vec![b'a'; 96 * 1024];
            let (_temp, namespace, _object, path) = authenticated_fixture(&original);
            let mut policy = namespace.policy().unwrap();
            // Keep a surviving prefix for the post-I/O mutation instead of unlinking.
            policy.policy.collection.max_delete_bytes = 64 * 1024;
            namespace
                .update_policy(policy.version, policy.policy)
                .unwrap();
            let fault = namespace
                .install_test_fault(Specification {
                    point,
                    operation: None,
                    skip_hits,
                    action: Action::Pause { timeout_ms: 10_000 },
                })
                .unwrap();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(|| sweep(&namespace, "macos-prefix-barrier"));
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut reached = false;
                while Instant::now() < deadline {
                    if namespace.test_fault_status().unwrap().unwrap().stage
                        == crate::managed::faults::Stage::Waiting
                    {
                        reached = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let mutation = (|| -> std::io::Result<()> {
                    let mut writer = File::options().write(true).open(&path)?;
                    let modified = writer.metadata()?.modified()?;
                    writer.write_all(b"changed previously verified prefix")?;
                    writer.sync_all()?;
                    writer.set_times(std::fs::FileTimes::new().set_modified(modified))?;
                    Ok(())
                })();
                namespace.release_test_fault(&fault.ticket).unwrap();
                let result = worker.join().unwrap();
                assert!(
                    reached,
                    "the required native content boundary was not exercised"
                );
                mutation.unwrap();
                result
            });
            assert_eq!(result.errors, 1, "{point:?}: {result:?}");
            assert_eq!(
                result.logical_bytes_reclaimed + result.recovered_logical_bytes,
                0
            );
            assert!(!result.verification_context_retained);
            let recovered = sweep(&namespace, "macos-prefix-recovery");
            assert_eq!(recovered.errors, 1, "{point:?}: {recovered:?}");
            assert_eq!(
                recovered.logical_bytes_reclaimed + recovered.recovered_logical_bytes,
                0
            );
            assert!(
                std::fs::read(&path)
                    .unwrap()
                    .starts_with(b"changed previously verified prefix")
            );
        }
    }

    #[cfg(windows)]
    #[test]
    fn benign_owned_ea_changes_require_content_authentication_without_an_ea_allowlist() {
        use std::os::windows::io::AsRawHandle;
        #[repr(C)]
        struct IoStatus {
            status: usize,
            information: usize,
        }
        #[link(name = "ntdll")]
        unsafe extern "system" {
            fn NtSetEaFile(
                file: *mut std::ffi::c_void,
                status: *mut IoStatus,
                buffer: *const std::ffi::c_void,
                length: u32,
            ) -> i32;
        }
        let original = [b'a'; 8192];
        let (_temp, namespace, object, path) = authenticated_fixture(&original);
        let sealed = fixture_member(&namespace, &object.id);
        let file = File::options().read(true).write(true).open(&path).unwrap();
        let before = super::super::storage::file_change(&file).unwrap();
        let ownership = super::super::Ownership::capture(&file).unwrap();
        let name = b"TGREP_TEST_STAMP";
        let value = b"owned fixture only";
        let mut bytes = vec![0_u8; 8];
        bytes[5] = name.len() as u8;
        bytes[6..8].copy_from_slice(&(value.len() as u16).to_le_bytes());
        bytes.extend_from_slice(name);
        bytes.push(0);
        bytes.extend_from_slice(value);
        let mut status = IoStatus {
            status: 0,
            information: 0,
        };
        // SAFETY: one fully encoded bounded EA for an owned disposable fixture,
        // with a synchronous live handle and native status output.
        assert_eq!(
            unsafe {
                NtSetEaFile(
                    file.as_raw_handle(),
                    &mut status,
                    bytes.as_ptr().cast(),
                    bytes.len() as u32,
                )
            },
            0
        );
        assert_eq!(super::super::Ownership::capture(&file).unwrap(), ownership);
        assert_ne!(super::super::storage::file_change(&file).unwrap(), before);
        drop(file);
        assert_eq!(std::fs::read(&path).unwrap(), original);
        let recorded = namespace.record_file(&object.id, "payload.bin").unwrap();
        assert_eq!(recorded.identity, sealed.identity);
        assert_eq!(recorded.ownership, sealed.ownership);
        assert_eq!(recorded.seal, sealed.seal);
        assert_eq!(recorded.logical_bytes, sealed.logical_bytes);
        assert_eq!(recorded.change[0], sealed.change[0]);
        assert_ne!(recorded.change[1], sealed.change[1]);
        assert!(!recorded.producer_open);
        let result = pass(&namespace, "benign-ea");
        assert_eq!(result.errors, 0, "{result:?}");
        assert_eq!(result.logical_bytes_reclaimed, object.logical_bytes);
        assert_eq!(result.removed, 1);
        assert!(result.verification_bytes >= original.len() as u64);
    }

    #[cfg(windows)]
    #[test]
    fn publication_authenticates_empty_and_multi_page_members_without_reopening_producers() {
        use std::io::{Seek, SeekFrom};
        let block = super::super::authentication::BLOCK_BYTES;
        let page = super::super::verification::PAGE_BYTES as usize;
        // The last length spans three verification pages and nine proof
        // fetches; distinct bytes make any lost or repeated read a mismatch.
        for length in [0, 35 * block + 3, 2 * page + 5 * block + 3] {
            let original: Vec<u8> = (0..length as u32)
                .map(|index| (index.wrapping_mul(2_654_435_761) >> 24) as u8)
                .collect();
            let (_temp, namespace, object, path) = authenticated_fixture(&original);
            let sealed = fixture_member(&namespace, &object.id);
            let recorded = namespace.record_file(&object.id, "payload.bin").unwrap();
            assert_eq!(recorded.seal, sealed.seal);
            assert_eq!(recorded.identity, sealed.identity);
            assert_eq!(recorded.ownership, sealed.ownership);
            assert_eq!(recorded.logical_bytes, length as u64);
            assert!(!recorded.producer_open);
            assert_eq!(
                namespace
                    .work_usage()
                    .unwrap()
                    .memory
                    .retained_private_estimate_bytes,
                0
            );
            let file = File::open(&path).unwrap();
            for producer_open in [false, true] {
                let error = namespace
                    .record_open_file_state(&object.id, "payload.bin", &file, producer_open)
                    .unwrap_err();
                assert_eq!(error.reason_code, "producer-member-modified");
            }
            assert_eq!(fixture_member(&namespace, &object.id), recorded);
            assert_eq!(std::fs::read(&path).unwrap(), original);
            drop(file);
            if length <= page {
                continue;
            }
            // Same identity, length and ownership: only the content hash of a
            // later page can reject these in-place edits.
            for offset in [page + page / 4 + 17, length - 1] {
                let write = |byte: u8| {
                    let mut writer = File::options().write(true).open(&path).unwrap();
                    writer.seek(SeekFrom::Start(offset as u64)).unwrap();
                    writer.write_all(&[byte]).unwrap();
                };
                let before = fixture_member(&namespace, &object.id);
                write(!original[offset]);
                let error = namespace
                    .record_file(&object.id, "payload.bin")
                    .unwrap_err();
                assert_eq!(error.reason_code, "member-modified", "{offset}: {error}");
                assert_eq!(
                    error.detail, "current payload differs from producer-intended content",
                    "{offset}"
                );
                assert_eq!(fixture_member(&namespace, &object.id), before);
                write(original[offset]);
                assert_eq!(
                    namespace
                        .record_file(&object.id, "payload.bin")
                        .unwrap()
                        .seal,
                    sealed.seal
                );
            }
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[cfg(windows)]
    #[test]
    fn publication_preserves_replaced_or_ownership_changed_members() {
        for replacement in [false, true] {
            let original = [b'a'; 8192];
            let (_temp, namespace, object, path) = authenticated_fixture(&original);
            let sealed = fixture_member(&namespace, &object.id);
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            if replacement {
                std::fs::rename(&path, path.with_extension("original")).unwrap();
                std::fs::write(&path, original).unwrap();
            } else {
                let mut changed = permissions.clone();
                changed.set_readonly(true);
                std::fs::set_permissions(&path, changed).unwrap();
            }
            let result = namespace.record_file(&object.id, "payload.bin");
            if !replacement {
                std::fs::set_permissions(&path, permissions).unwrap();
            }
            let error = result.unwrap_err();
            assert!(
                matches!(
                    error.category,
                    ErrorCategory::StaleIdentity | ErrorCategory::Permission
                ),
                "{error}"
            );
            assert_eq!(error.committed_state, CommitState::NotCommitted);
            assert_eq!(fixture_member(&namespace, &object.id), sealed);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[cfg(windows)]
    #[test]
    fn publication_requires_complete_unwithdrawn_producer_inventory() {
        let original = [b'a'; 8192];
        let (_temp, namespace, object, path) = authenticated_fixture(&original);
        let sealed = fixture_member(&namespace, &object.id);
        let directory = namespace.objects.child(object.id.as_str()).unwrap();
        let _memory = namespace
            .verification_scratch(super::super::verification::MEMORY_BYTES)
            .unwrap();
        for case in 0..8 {
            let mut member = sealed.clone();
            match case {
                0 => member.seal = None,
                1 => member.seal.as_mut().unwrap().blocks -= 1,
                2 => member.producer_open = true,
                3 => member.removed = true,
                4 => member.pending_length = Some(member.logical_bytes),
                5 => member.pending_manifest = Some(member.seal.as_ref().unwrap().manifest),
                6 => member.credited_logical_bytes = 1,
                7 => member.credited_allocated_bytes = 1,
                _ => unreachable!(),
            }
            assert!(
                super::super::verification::authenticate_complete_member(
                    &namespace, &directory, &object.id, &member, None,
                )
                .is_err(),
                "invalid producer inventory case {case} was accepted"
            );
        }
        assert_eq!(fixture_member(&namespace, &object.id), sealed);
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[cfg(windows)]
    #[test]
    fn publication_holds_native_protection_through_inventory_commit() {
        for (point, mutate_ownership) in [
            (Point::MemberVerificationPage, false),
            (Point::MemberVerified, false),
            (Point::CatalogBeforeCommit, false),
            (Point::CatalogBeforeCommit, true),
        ] {
            let original = [b'a'; 8192];
            let (_temp, namespace, object, path) = authenticated_fixture(&original);
            let sealed = fixture_member(&namespace, &object.id);
            let permissions = std::fs::metadata(&path).unwrap().permissions();
            let fault = namespace
                .install_test_fault(Specification {
                    point,
                    operation: None,
                    skip_hits: 0,
                    action: Action::Pause { timeout_ms: 10_000 },
                })
                .unwrap();
            let result = std::thread::scope(|scope| {
                let worker = scope.spawn(|| namespace.record_file(&object.id, "payload.bin"));
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut reached = false;
                while Instant::now() < deadline {
                    if namespace.test_fault_status().unwrap().unwrap().stage
                        == crate::managed::faults::Stage::Waiting
                    {
                        reached = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                let writer = File::options().write(true).open(&path);
                let renamed = std::fs::rename(&path, path.with_extension("renamed"));
                let ownership = if mutate_ownership {
                    let mut changed = permissions.clone();
                    changed.set_readonly(true);
                    std::fs::set_permissions(&path, changed)
                } else {
                    Ok(())
                };
                namespace.release_test_fault(&fault.ticket).unwrap();
                let result = worker.join().unwrap();
                if mutate_ownership {
                    std::fs::set_permissions(&path, permissions).unwrap();
                }
                assert!(reached, "the {point:?} boundary was not exercised");
                assert!(writer.is_err(), "verification permitted an external writer");
                assert!(
                    renamed.is_err(),
                    "verification permitted member replacement"
                );
                ownership.unwrap();
                result
            });
            if mutate_ownership {
                let error = result.unwrap_err();
                assert_eq!(error.category, ErrorCategory::StaleIdentity);
                assert_eq!(error.committed_state, CommitState::Committed);
            } else {
                assert_eq!(result.unwrap().seal, sealed.seal);
            }
            assert_eq!(fixture_member(&namespace, &object.id).seal, sealed.seal);
            assert_eq!(std::fs::read(&path).unwrap(), original);
        }
    }

    #[cfg(windows)]
    #[test]
    fn publication_does_not_bypass_retained_writable_mappings() {
        let original = [b'a'; 8192];
        let (_temp, namespace, object, path) = authenticated_fixture(&original);
        let sealed = fixture_member(&namespace, &object.id);
        let mapping = {
            let file = File::options().read(true).write(true).open(&path).unwrap();
            // SAFETY: only this owned disposable fixture is writable-mapped.
            unsafe { memmap2::MmapOptions::new().map_mut(&file).unwrap() }
        };
        let error = namespace
            .record_file(&object.id, "payload.bin")
            .unwrap_err();
        assert_eq!(error.category, ErrorCategory::Busy);
        assert_eq!(error.reason_code, "windows-sharing-or-mapping");
        assert_eq!(fixture_member(&namespace, &object.id), sealed);
        drop(mapping);
        assert_eq!(
            namespace
                .record_file(&object.id, "payload.bin")
                .unwrap()
                .seal,
            sealed.seal
        );
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn single_page_passes_resume_member_deletion_without_spending_the_page_on_a_cached_id() {
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.retention = crate::managed::policy::Retention::Bounded { target_bytes: 1 };
        policy.collection.chunk_bytes = 4096;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let build = namespace
            .accept_system_operation(
                Token::parse("single-page-input").unwrap(),
                "build",
                serde_json::json!({}),
            )
            .unwrap();
        let permit = namespace
            .reserve(
                &build.id,
                None,
                WorkRequest {
                    allocation_version: 1,
                    staging_bytes: 1024 * 1024,
                    private_bytes: 1024 * 1024,
                    slots: 1,
                },
            )
            .unwrap();
        let (object, pin) = namespace
            .create_object(ObjectKind::Generation, None, &permit)
            .unwrap();
        let mut writer = crate::managed::work::ChargedWriter::new(
            Arc::clone(&pin),
            "payload.bin",
            Arc::clone(&permit),
        )
        .unwrap();
        writer.write_all(&vec![b'x'; 10 * 1024]).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        namespace.publish_object(&object.id, None, None).unwrap();
        let bytes = namespace.object(&object.id).unwrap().logical_bytes;
        drop((pin, permit));
        let mut request = CollectionRequest {
            policy_version: 1,
            allocation_version: 1,
            bounds: CollectionBounds {
                max_duration_ms: 1000,
                max_examined: 1,
                max_removed: 1,
                max_delete_bytes: 4096,
                max_pages: 1,
            },
            cursor: None,
            protect: Vec::new(),
        };
        let mut reclaimed = 0;
        let mut removed = 0;
        for sequence in 0..32 {
            let operation = namespace
                .accept_system_operation(
                    Token::parse(format!("single-page-{sequence}")).unwrap(),
                    "collection",
                    serde_json::to_value(&request).unwrap(),
                )
                .unwrap();
            let progress = namespace.collect_pass(&operation.id, &request).unwrap();
            assert!(progress.pages <= 1 && progress.examined <= 1 && progress.removed <= 1);
            assert!(progress.logical_bytes_reclaimed <= 4096);
            assert_eq!(progress.errors, 0, "{progress:?}");
            reclaimed += progress.logical_bytes_reclaimed;
            removed += progress.removed;
            request.cursor = progress.next;
            if removed != 0 {
                break;
            }
        }
        assert_eq!(removed, 1, "a valid one-page budget must make progress");
        assert_eq!(reclaimed, bytes);
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
        assert!(
            !namespace
                .path()
                .join("objects")
                .join(object.id.as_str())
                .exists()
        );
    }

    #[test]
    fn collection_requires_new_proven_grace_after_clock_rollback_restart_or_missing_age() {
        use crate::managed::clock::{Clock, Stamp};
        use std::sync::Mutex;
        struct TestClock(Mutex<Stamp>);
        impl Clock for TestClock {
            fn now(&self) -> Result<Stamp> {
                Ok(self.0.lock().unwrap().clone())
            }
        }
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        // Stay under target: an over-target namespace waives this grace.
        policy.retention = crate::managed::policy::Retention::Bounded {
            target_bytes: 1 << 40,
        };
        policy.collection.generation_grace_ms = 1000;
        policy.collection.max_pages = 64;
        let mut namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        let clock = Arc::new(TestClock(Mutex::new(Stamp {
            boot: "a".into(),
            millis: 0,
            wall_millis: 10000,
        })));
        Arc::get_mut(&mut namespace).unwrap().clock = clock.clone();
        namespace.activate().unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("generation").unwrap(),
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
                    staging_bytes: 1048576,
                    private_bytes: 1048576,
                    slots: 1,
                },
            )
            .unwrap();
        let (object, pin) = namespace
            .create_object(ObjectKind::Generation, None, &permit)
            .unwrap();
        namespace.publish_object(&object.id, None, None).unwrap();
        drop((pin, permit));
        for (index, boot, millis, wall) in [
            (0, "a", 0, 10000),
            (1, "a", 999, 10999),
            (2, "a", 1000, 9000),
            (3, "a", 1999, 9999),
            (4, "b", 2000, 11000),
            (5, "b", 2999, 11999),
        ] {
            *clock.0.lock().unwrap() = Stamp {
                boot: boot.into(),
                millis,
                wall_millis: wall,
            };
            let progress = pass(&namespace, &format!("grace-{index}"));
            assert_eq!(progress.logical_bytes_reclaimed, 0, "{progress:?}");
            assert_eq!(
                namespace.object(&object.id).unwrap().state,
                ObjectState::Published
            );
        }
        namespace
            .transaction(|transaction| {
                let mut object = object_row(transaction, &object.id)?;
                object.idle_evidence = None;
                save_object(transaction, &mut object)
            })
            .unwrap();
        *clock.0.lock().unwrap() = Stamp {
            boot: "b".into(),
            millis: 5000,
            wall_millis: 14000,
        };
        assert_eq!(pass(&namespace, "missing-age").logical_bytes_reclaimed, 0);
        *clock.0.lock().unwrap() = Stamp {
            boot: "b".into(),
            millis: 6000,
            wall_millis: 15000,
        };
        let expired = pass(&namespace, "proved-grace");
        assert_eq!(expired.errors, 0, "{expired:?}");
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
    }

    #[test]
    fn over_target_storage_reclaims_the_least_recent_unreferenced_generation_before_its_grace() {
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.retention = crate::managed::policy::Retention::Bounded {
            target_bytes: 1 << 40,
        };
        policy.collection.generation_grace_ms = 86_400_000;
        policy.collection.max_pages = 64;
        policy.collection.max_delete_bytes = 8 * MIB;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let generations = (0..2)
            .map(|index| {
                let operation = namespace
                    .accept_system_operation(
                        Token::parse(format!("generation-{index}")).unwrap(),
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
                            staging_bytes: 8 * MIB,
                            private_bytes: MIB,
                            slots: 1,
                        },
                    )
                    .unwrap();
                let (object, pin) = namespace
                    .create_object(ObjectKind::Generation, None, &permit)
                    .unwrap();
                let mut writer = crate::managed::work::ChargedWriter::new(
                    Arc::clone(&pin),
                    "payload.bin",
                    Arc::clone(&permit),
                )
                .unwrap();
                writer.write_all(&vec![b'g'; 4 * MIB as usize]).unwrap();
                writer.sync_all().unwrap();
                drop(writer);
                namespace.publish_object(&object.id, None, None).unwrap();
                drop((pin, permit));
                namespace
                    .record_operation_result(&operation.id, Ok(serde_json::json!({})), true)
                    .unwrap();
                object.id
            })
            .collect::<Vec<_>>();
        let state = |id: &Id| namespace.object(id).unwrap().state;

        let under = sweep(&namespace, "under-target");
        assert_eq!(under.logical_bytes_reclaimed, 0, "{under:?}");
        assert!(
            generations
                .iter()
                .all(|id| state(id) == ObjectState::Published)
        );

        // Removing one generation restores the target, with headroom for
        // catalog growth while the pass journals its deletion.
        let known = namespace.work_usage().unwrap().storage.known_logical_bytes;
        let mut current = namespace.policy().unwrap();
        current.policy.retention = crate::managed::policy::Retention::Bounded {
            target_bytes: known - 2 * MIB,
        };
        namespace
            .update_policy(current.version, current.policy)
            .unwrap();
        let over = sweep(&namespace, "over-target");
        assert_eq!(over.errors, 0, "{over:?}");
        assert_eq!(state(&generations[0]), ObjectState::Removed, "{over:?}");
        assert_eq!(state(&generations[1]), ObjectState::Published, "{over:?}");
        assert_eq!(
            namespace
                .work_usage()
                .unwrap()
                .storage
                .known_budget_shortfall_bytes,
            Some(0)
        );
    }

    #[test]
    fn reclaimable_catalog_wal_does_not_waive_generation_grace() {
        use crate::managed::faults::Stage;
        const MIB: u64 = 1024 * 1024;
        let temp = tempfile::tempdir().unwrap();
        let mut policy = crate::managed::policy::fixture_policy();
        policy.retention = Retention::Bounded {
            target_bytes: 1 << 40,
        };
        policy.collection.generation_grace_ms = 86_400_000;
        let namespace =
            Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
        namespace.activate().unwrap();
        let operation = namespace
            .accept_system_operation(
                Token::parse("generation").unwrap(),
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
                    staging_bytes: 2 * MIB,
                    private_bytes: MIB,
                    slots: 1,
                },
            )
            .unwrap();
        let (generation, pin) = namespace
            .create_object(ObjectKind::Generation, None, &permit)
            .unwrap();
        let mut writer = crate::managed::work::ChargedWriter::new(
            Arc::clone(&pin),
            "payload.bin",
            Arc::clone(&permit),
        )
        .unwrap();
        writer.write_all(&vec![b'g'; MIB as usize]).unwrap();
        writer.sync_all().unwrap();
        drop(writer);
        namespace
            .publish_object(&generation.id, None, None)
            .unwrap();
        drop((pin, permit));
        namespace
            .record_operation_result(&operation.id, Ok(serde_json::json!({})), true)
            .unwrap();
        let shortfall = || {
            namespace
                .work_usage()
                .unwrap()
                .storage
                .known_budget_shortfall_bytes
                .unwrap()
        };

        namespace.truncate_catalog_wal().unwrap();
        let known = namespace.work_usage().unwrap().storage.known_logical_bytes;
        let mut current = namespace.policy().unwrap();
        current.policy.retention = Retention::Bounded {
            target_bytes: known + 128 * 1024,
        };
        namespace
            .update_policy(current.version, current.policy)
            .unwrap();
        namespace.truncate_catalog_wal().unwrap();
        assert_eq!(shortfall(), 0);
        // Committed catalog writes alone take known storage over the target.
        let grow_wal = || {
            for _ in 0..1000 {
                if shortfall() > 0 {
                    break;
                }
                let allocation = namespace.allocation().unwrap();
                namespace
                    .update_allocation(allocation.version, allocation)
                    .unwrap();
            }
            assert!(shortfall() > 0);
        };
        grow_wal();

        let eligibility = namespace.eligibility(&generation.id).unwrap();
        assert!(!eligibility.eligible, "{eligibility:?}");
        assert_eq!(eligibility.reasons, ["minimum-idle-age"]);
        assert_eq!(shortfall(), 0);

        // Another view truncates the WAL while collection measures storage, so
        // the shortfall collection observed earlier no longer holds.
        grow_wal();
        let fault = namespace
            .install_test_fault(Specification {
                point: Point::CollectionWalObserved,
                operation: None,
                skip_hits: 0,
                action: Action::Pause { timeout_ms: 10_000 },
            })
            .unwrap();
        let (eligibility, reached) = std::thread::scope(|scope| {
            let worker = scope.spawn(|| namespace.eligibility(&generation.id));
            let deadline = Instant::now() + Duration::from_secs(5);
            let reached = loop {
                if namespace.test_fault_status().unwrap().unwrap().stage == Stage::Waiting {
                    break true;
                }
                if Instant::now() >= deadline {
                    break false;
                }
                std::thread::sleep(Duration::from_millis(2));
            };
            assert!(namespace.truncate_catalog_wal().unwrap());
            namespace.release_test_fault(&fault.ticket).unwrap();
            (worker.join().unwrap().unwrap(), reached)
        });
        assert!(reached, "the storage measurement did not pause");
        assert!(!eligibility.eligible, "{eligibility:?}");
        assert_eq!(eligibility.reasons, ["minimum-idle-age"]);
        assert_eq!(shortfall(), 0);

        // Once objects alone exceed the target, a checkpoint cannot avoid
        // eviction, so the waiver keeps the WAL rather than rewriting it.
        let wal = || {
            std::fs::metadata(namespace.path().join("catalog.sqlite-wal"))
                .unwrap()
                .len()
        };
        let mut current = namespace.policy().unwrap();
        current.policy.retention = Retention::Bounded {
            target_bytes: MIB / 2,
        };
        namespace
            .update_policy(current.version, current.policy)
            .unwrap();
        let retained = wal();
        assert!(retained > 0 && shortfall() > retained);
        let eligibility = namespace.eligibility(&generation.id).unwrap();
        assert!(eligibility.eligible, "{eligibility:?}");
        assert_eq!(wal(), retained);
    }

    #[test]
    fn lru_traversal_excludes_new_and_moving_objects_without_losing_its_selected_order() {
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
                Token::parse("stages").unwrap(),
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
        let mut objects = Vec::new();
        for _ in 0..3 {
            let (object, pin) = namespace
                .create_object(ObjectKind::BuildStage, None, &permit)
                .unwrap();
            namespace.publish_object(&object.id, None, None).unwrap();
            objects.push((object, pin));
        }
        let revision = namespace
            .read(|connection| {
                Ok(connection.query_row(
                    "SELECT revision FROM state WHERE singleton=1",
                    [],
                    |row| super::super::catalog::unsigned(row, 0),
                )?)
            })
            .unwrap();
        let mut cursor = CollectionCursor {
            phase: 2,
            through_use: Some(revision),
            ..Default::default()
        };
        let first = namespace
            .next_collection_object(&mut cursor)
            .unwrap()
            .unwrap();
        assert_eq!(first, objects[0].0.id);
        let selected_use = cursor.current_use.unwrap();
        namespace
            .transaction(|transaction| {
                super::super::catalog::touch_object(transaction, &first)?;
                super::super::catalog::touch_object(transaction, &objects[1].0.id)
            })
            .unwrap();
        objects.push(
            namespace
                .create_object(ObjectKind::BuildStage, None, &permit)
                .unwrap(),
        );
        assert!(namespace.object(&first).unwrap().use_sequence > revision);
        cursor.after = Some(first);
        cursor.after_use = cursor.current_use.take().unwrap();
        assert_eq!(cursor.after_use, selected_use);
        let last = namespace
            .next_collection_object(&mut cursor)
            .unwrap()
            .unwrap();
        assert_eq!(last, objects[2].0.id);
        cursor.after = Some(last);
        cursor.after_use = cursor.current_use.take().unwrap();
        assert!(
            namespace
                .next_collection_object(&mut cursor)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn pending_intent_preserves_unexpected_mutations_and_recovers_only_its_exact_truncation() {
        for (changed_length, authentic_truncation) in [
            (8192, false),
            (8193, false),
            (4095, false),
            (0, false),
            (4096, true),
            (4096, false),
        ] {
            let temp = tempfile::tempdir().unwrap();
            let mut policy = crate::managed::policy::fixture_policy();
            policy.collection.chunk_bytes = 4096;
            // A budget below the payload makes verification span passes and keeps
            // the first intent a tail truncation; a member that fits the budget
            // would be unlinked in one step instead.
            policy.collection.max_delete_bytes = 8191;
            policy.collection.max_pages = 64;
            let namespace =
                Namespace::initialize_identity(&"a".repeat(64), temp.path(), policy).unwrap();
            namespace.activate().unwrap();
            let operation = namespace
                .accept_system_operation(
                    Token::parse("stage").unwrap(),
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
            let (object, pin) = namespace
                .create_object(ObjectKind::BuildStage, None, &permit)
                .unwrap();
            let mut writer = super::super::work::ChargedWriter::new(
                Arc::clone(&pin),
                "payload.bin",
                Arc::clone(&permit),
            )
            .unwrap();
            writer.write_all(&vec![b'a'; 8192]).unwrap();
            writer.sync_all().unwrap();
            drop((writer, permit, pin));
            namespace
                .transaction(|transaction| {
                    let mut object = object_row(transaction, &object.id)?;
                    object.state = ObjectState::Retired;
                    save_object(transaction, &mut object)
                })
                .unwrap();
            namespace
                .install_test_fault(Specification {
                    point: Point::MemberIntentSaved,
                    operation: None,
                    skip_hits: 0,
                    action: Action::Error {
                        category: ErrorCategory::Io,
                    },
                })
                .unwrap();
            let interrupted = sweep(&namespace, "intent");
            assert_eq!(interrupted.errors, 1, "{interrupted:?}");
            assert_eq!(interrupted.logical_bytes_reclaimed, 0);
            let path = namespace
                .path()
                .join("objects")
                .join(object.id.as_str())
                .join("payload.bin");
            if authentic_truncation {
                let file = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
                file.set_len(changed_length).unwrap();
                file.sync_all().unwrap();
            } else {
                std::fs::write(&path, vec![b'b'; changed_length as usize]).unwrap();
            }
            let resumed = sweep(&namespace, "resume");
            if authentic_truncation {
                assert_eq!(resumed.errors, 0, "{resumed:?}");
                assert_eq!(resumed.recovered_logical_bytes, 4096);
                assert_eq!(
                    namespace.object(&object.id).unwrap().state,
                    ObjectState::Removed
                );
            } else {
                assert_eq!(
                    resumed.logical_bytes_reclaimed + resumed.recovered_logical_bytes,
                    0
                );
                assert_eq!(resumed.errors, 1, "{resumed:?}");
                assert_eq!(resumed.details[0].reasons, ["member-modified"]);
                assert_eq!(
                    std::fs::read(&path).unwrap(),
                    vec![b'b'; changed_length as usize]
                );
                assert_eq!(
                    namespace.object(&object.id).unwrap().state,
                    ObjectState::PendingDeletion
                );
            }
        }
    }

    #[test]
    fn verified_member_within_the_byte_budget_is_unlinked_in_one_step() {
        let payload = vec![b'a'; 40_000];
        let (_temp, namespace, object, path) = authenticated_fixture(&payload);
        let progress = pass(&namespace, "unlink");
        assert_eq!(progress.errors, 0, "{progress:?}");
        assert_eq!(progress.removed, 1, "{progress:?}");
        // Chunked truncation would need ten 4 KiB steps for this member alone.
        assert!(progress.pages < 10, "{progress:?}");
        assert!(progress.logical_bytes_reclaimed >= payload.len() as u64);
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
        assert!(!path.exists());
    }

    #[test]
    fn cleanup_reclaims_deleted_member_proofs_before_the_object_is_removed() {
        let payload = vec![b'a'; 32 * 1024];
        let (_temp, namespace, object, path) = authenticated_fixture(&payload);
        let mut policy = namespace.policy().unwrap();
        policy.policy.collection.max_delete_bytes = payload.len() as u64;
        namespace
            .update_policy(policy.version, policy.policy)
            .unwrap();
        let proof_count = |name: &str| -> u64 {
            namespace
                .read(|connection| {
                    Ok(connection.query_row(
                        "SELECT count(*) FROM member_seals WHERE object_id=?1 AND name=?2",
                        params![object.id.as_str(), name],
                        |row| super::super::catalog::unsigned(row, 0),
                    )?)
                })
                .unwrap()
        };
        let payload_proofs = proof_count("payload.bin");
        let header_proofs = proof_count("object.json");
        assert!(payload_proofs > 0 && header_proofs > 0);

        let first = pass(&namespace, "partial-unlink");
        assert_eq!(first.errors, 0, "{first:?}");
        assert_eq!(first.logical_bytes_reclaimed, payload.len() as u64);
        assert_eq!(first.removed, 0);
        assert!(!path.exists());
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::PendingDeletion
        );
        let cleanup = namespace
            .recover_pass(Some(super::super::RecoveryCursor {
                phase: 5,
                ..Default::default()
            }))
            .unwrap();
        assert!(cleanup.issues.is_empty(), "{cleanup:?}");
        assert_eq!(u64::from(cleanup.cleanup.proof_rows), payload_proofs);
        assert_eq!(cleanup.cleanup.member_rows, 0);
        assert_eq!(proof_count("payload.bin"), 0);
        assert_eq!(proof_count("object.json"), header_proofs);

        let second = pass(&namespace, "finish-unlink");
        assert_eq!(second.errors, 0, "{second:?}");
        assert_eq!(second.removed, 1);
        assert_eq!(
            first.logical_bytes_reclaimed + second.logical_bytes_reclaimed,
            object.logical_bytes
        );
        assert_eq!(
            namespace.object(&object.id).unwrap().state,
            ObjectState::Removed
        );
    }

    #[test]
    fn collection_progress_is_not_published_from_a_rolled_back_transaction() {
        for point in [Point::CatalogBeforeCommit, Point::CatalogAfterCommit] {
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
                    crate::managed::Token::parse("journal-test").unwrap(),
                    "collection",
                    serde_json::json!({}),
                )
                .unwrap();
            let mut progress = CollectionProgress::default();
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
            let error = namespace
                .collection_transaction(&operation.id, &mut progress, |_, next| {
                    next.pages = 1;
                    Ok(())
                })
                .unwrap_err();
            assert_eq!(error.reason_code, "collection-journal-update");
            assert_eq!(
                progress.pages, 0,
                "failed return must not publish unconfirmed in-memory progress"
            );
            let receipt = namespace.operation(&operation.id).unwrap();
            if point == Point::CatalogBeforeCommit {
                assert_eq!(receipt.progress, serde_json::json!({}));
                assert_eq!(receipt.committed_state, CommitState::NotCommitted);
            } else {
                let saved: CollectionProgress = serde_json::from_value(receipt.progress).unwrap();
                assert_eq!(
                    saved.pages, 1,
                    "postcommit failure retains exactly the durable progress"
                );
                assert_eq!(receipt.committed_state, CommitState::Committed);
                assert_eq!(
                    saved.elapsed_nanos, None,
                    "an interrupted pass has no invented timing"
                );
            }
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Eligibility {
    pub object: Id,
    pub state: ObjectState,
    pub eligible: bool,
    pub reasons: Vec<String>,
    pub references: Vec<ReferenceCount>,
    pub logical_bytes: u64,
    pub allocated_bytes: Measurement<u64>,
    pub idle_millis: Measurement<u64>,
}

#[derive(Debug, Serialize)]
pub struct CollectionPreview {
    pub policy_version: u64,
    pub allocation_version: u64,
    pub catalog_revision: u64,
    pub examined: usize,
    pub objects: Vec<Eligibility>,
    pub next: Option<CatalogCursor>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionBounds {
    pub max_duration_ms: u64,
    pub max_examined: u32,
    pub max_removed: u32,
    pub max_delete_bytes: u64,
    pub max_pages: u32,
}

impl CollectionBounds {
    pub fn from_policy(policy: &super::policy::CollectionPolicy) -> Self {
        Self {
            max_duration_ms: policy.max_duration_ms,
            max_examined: policy.max_examined,
            max_removed: policy.max_removed,
            max_delete_bytes: policy.max_delete_bytes,
            max_pages: policy.max_pages,
        }
    }
    fn validate(&self, policy: &super::policy::CollectionPolicy) -> Result<()> {
        for (requested, configured) in [
            (self.max_duration_ms, policy.max_duration_ms),
            (u64::from(self.max_examined), u64::from(policy.max_examined)),
            (u64::from(self.max_removed), u64::from(policy.max_removed)),
            (self.max_delete_bytes, policy.max_delete_bytes),
            (u64::from(self.max_pages), u64::from(policy.max_pages)),
        ] {
            if requested == 0 || requested > configured {
                return Err(Error::invalid(
                    "collection bounds must be positive and not exceed effective policy",
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionCursor {
    pub phase: u8,
    pub after: Option<Id>,
    pub after_use: u64,
    pub current: Option<Id>,
    #[serde(default)]
    pub current_use: Option<u64>,
    #[serde(default)]
    pub through_use: Option<u64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionRequest {
    pub policy_version: u64,
    pub allocation_version: u64,
    pub bounds: CollectionBounds,
    pub cursor: Option<CollectionCursor>,
    /// Worktree roots about to be attached. A pass leaves the published
    /// generation and checkpoint of each root's view in place, because
    /// reclaiming them only makes that attachment rebuild the same bytes.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub protect: Vec<std::path::PathBuf>,
}

/// Bounds the roots one collection request may protect.
const MAX_PROTECTED_ROOTS: usize = 64;

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionSkip {
    pub object: Id,
    pub reasons: Vec<String>,
    pub error: Option<serde_json::Value>,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CollectionProgress {
    pub examined: u32,
    pub retired: u32,
    pub removed: u32,
    pub recovered_objects: u32,
    pub pages: u32,
    pub verification_bytes: u64,
    pub proof_rows_verified: u64,
    pub verification_pages: u32,
    pub verification_restarts: u32,
    pub verification_context_retained: bool,
    pub logical_bytes_reclaimed: u64,
    pub allocated_bytes_reclaimed: u64,
    pub recovered_logical_bytes: u64,
    pub recovered_allocated_bytes: u64,
    pub allocation_measurement_unavailable: bool,
    pub elapsed_nanos: Option<u64>,
    pub elapsed_budget_exceeded: Option<bool>,
    pub skipped: u32,
    pub errors: u32,
    pub omitted_skip_details: u32,
    pub details: Vec<CollectionSkip>,
    pub next: Option<CollectionCursor>,
    pub cancelled: bool,
}

fn exclusive_guard(namespace: &Namespace, object: &ObjectRecord) -> Result<File> {
    let expected = object
        .guard_identity
        .as_ref()
        .ok_or_else(|| Error::corrupt("object has no sealed guard identity"))?;
    let guard = namespace.open_control(&namespace.guards, &format!("{}.lock", object.id), true)?;
    if &FileIdentity::of(&guard)? != expected {
        return Err(Error::corrupt("object guard was replaced"));
    }
    fs2::FileExt::try_lock_exclusive(&guard)
        .map_err(|error| lock_error(error, "object-readers-active"))?;
    Ok(guard)
}

fn checked_directory(namespace: &Namespace, object: &ObjectRecord) -> Result<Arc<Directory>> {
    let expected = object
        .directory_identity
        .as_ref()
        .ok_or_else(|| Error::corrupt("object directory identity is unsealed"))?;
    let directory = namespace.objects.child(object.id.as_str())?;
    if &directory.identity()? != expected {
        return Err(Error::new(
            ErrorCategory::StaleIdentity,
            "object-directory-replaced",
            "refusing a different physical container",
        ));
    }
    Ok(directory)
}

impl Namespace {
    pub fn reference_counts(&self, id: &Id) -> Result<Vec<ReferenceCount>> {
        self.read(|connection| {
            let mut statement = connection.prepare(
                "SELECT source_kind,count(*) FROM refs WHERE target=?1 GROUP BY source_kind",
            )?;
            let rows = statement.query_map([id.as_str()], |row| {
                Ok(ReferenceCount {
                    kind: row.get(0)?,
                    count: super::catalog::unsigned(row, 1)?,
                })
            })?;
            Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
        })
    }

    fn eligibility_locked(&self, object: &ObjectRecord, record_age: bool) -> Result<Eligibility> {
        let policy = self.policy()?.policy;
        let references = self.reference_counts(&object.id)?;
        let mut result = Eligibility {
            object: object.id.clone(),
            state: object.state,
            eligible: false,
            reasons: Vec::new(),
            references,
            logical_bytes: object.logical_bytes,
            allocated_bytes: object.allocated_bytes.clone(),
            idle_millis: Measurement::Unavailable {
                reason: "not-observed-inactive".into(),
            },
        };
        if object.state == ObjectState::Removed {
            result.reasons.push("already-removed".into());
            return Ok(result);
        }
        if object.state == ObjectState::Quarantined {
            result.reasons.push("quarantined-identity".into());
        }
        if !result.references.is_empty() {
            result.reasons.push("catalog-references".into());
        }
        if let Some(operation) = &object.operation {
            let reserved: bool = self.read(|connection| {
                Ok(connection.query_row(
                    "SELECT EXISTS(SELECT 1 FROM reservations WHERE operation_id=?1)",
                    [operation.as_str()],
                    |row| row.get(0),
                )?)
            })?;
            if reserved {
                result.reasons.push("producer-reservation-active".into());
            }
        }
        let unsealed: bool = self.read(|connection| Ok(connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM member_creations WHERE object_id=?1)
             OR EXISTS(SELECT 1 FROM members WHERE object_id=?1 AND
               (json_extract(record,'$.producer_open')=1 OR json_extract(record,'$.seal.format') IS NOT ?2))",
            params![object.id.as_str(), super::authentication::FORMAT], |row| row.get(0),
        )?))?;
        if unsealed {
            result.reasons.push("producer-inventory-incomplete".into());
        }
        if object.state == ObjectState::Published
            && matches!(policy.retention, super::policy::Retention::RetainAll)
        {
            result.reasons.push("retain-all-policy".into());
        }
        if object.state == ObjectState::Preparing {
            match object
                .operation
                .as_ref()
                .map(|id| self.operation(id))
                .transpose()?
            {
                Some(operation)
                    if matches!(
                        operation.state,
                        OperationState::Completed
                            | OperationState::Cancelled
                            | OperationState::Failed
                    ) => {}
                _ => {
                    match object
                        .owner
                        .as_ref()
                        .map(|id| self.inspect_owner(id))
                        .transpose()?
                    {
                        Some(owner)
                            if owner.registered && owner.last_proof == super::OwnerProof::Ended => {
                        }
                        Some(owner) if owner.released => {}
                        _ => result
                            .reasons
                            .push("preparation-owner-not-proven-ended".into()),
                    }
                }
            }
        }
        if !result.reasons.is_empty() {
            return Ok(result);
        }
        if matches!(
            object.state,
            ObjectState::Retired | ObjectState::PendingDeletion
        ) {
            result.idle_millis = Measurement::Unavailable {
                reason: "already-withdrawn-age-not-required".into(),
            };
            result.eligible = true;
            return Ok(result);
        }
        let grace = if object.kind == ObjectKind::Checkpoint {
            policy.collection.checkpoint_grace_ms
        } else if object.kind == ObjectKind::Generation {
            policy.collection.generation_grace_ms
        } else {
            0
        };
        // An unprotected generation or checkpoint is only a reuse cache. Once
        // known storage exceeds the effective target, holding it for the idle
        // grace keeps the namespace over target, so the least-recently-used
        // traversal may reclaim it until the target is met again.
        let grace = if grace != 0 && self.over_storage_target()? {
            0
        } else {
            grace
        };
        let previous: Option<IdleEvidence> = object
            .idle_evidence
            .clone()
            .map(serde_json::from_value)
            .transpose()?;
        let stamp = self.clock.now()?;
        let (idle, known) = advance_idle(previous.as_ref(), stamp, object.use_sequence);
        result.idle_millis = if known || grace == 0 {
            Measurement::Observed {
                value: idle.proven_millis,
            }
        } else {
            Measurement::Unavailable {
                reason: "age-not-yet-proven".into(),
            }
        };
        if record_age {
            self.transaction(|transaction| {
                let mut current = object_row(transaction, &object.id)?;
                if current.use_sequence != object.use_sequence || current.state != object.state {
                    return Err(Error::busy("eligibility-changed"));
                }
                current.idle_evidence = Some(serde_json::to_value(&idle)?);
                save_object(transaction, &mut current)
            })?;
        }
        if idle.proven_millis < grace || (!known && grace != 0) {
            result.reasons.push("minimum-idle-age".into());
        } else {
            result.eligible = true;
        }
        Ok(result)
    }

    fn over_storage_target(&self) -> Result<bool> {
        let shortfall = || -> Result<u64> {
            Ok(self
                .work_usage()?
                .storage
                .known_budget_shortfall_bytes
                .unwrap_or(0))
        };
        // Storage charges the catalog WAL, whose committed frames a checkpoint
        // reclaims without evicting a reuse cache. Per-object progress writes
        // refill it, so checkpoint only when the WAL could cover the shortfall.
        // The WAL is measured first, and any checkpoint attempt is followed by
        // a remeasurement, so a waiver always rests on the latest shortfall,
        // including after another view truncated the WAL.
        let wal = super::catalog_io::file_bytes(&self.directory, "catalog.sqlite-wal")?;
        self.fault(super::faults::Point::CollectionWalObserved, None)?;
        let bytes = shortfall()?;
        if bytes == 0 || bytes > wal {
            return Ok(bytes > 0);
        }
        self.truncate_catalog_wal()?;
        Ok(shortfall()? > 0)
    }

    pub fn eligibility(&self, id: &Id) -> Result<Eligibility> {
        let object = self.object(id)?;
        let mut eligibility = self.eligibility_locked(&object, false)?;
        if object.state != ObjectState::Removed {
            match exclusive_guard(self, &object) {
                Ok(_guard) => {
                    checked_directory(self, &object)?;
                }
                Err(error) if error.category == ErrorCategory::Busy => {
                    eligibility.eligible = false;
                    eligibility.reasons.push("object-readers-active".into());
                }
                Err(error) => return Err(error),
            }
        }
        Ok(eligibility)
    }

    pub fn preview_collection(&self, cursor: Option<CatalogCursor>) -> Result<CollectionPreview> {
        let policy_version = self.policy()?.version;
        let allocation_version = self.allocation()?.version;
        let page = self.page(cursor)?;
        let objects = page
            .objects
            .into_iter()
            .map(|object| self.eligibility(&object.id))
            .collect::<Result<Vec<_>>>()?;
        Ok(CollectionPreview {
            policy_version,
            allocation_version,
            catalog_revision: page.revision,
            examined: page.examined,
            objects,
            next: page.next,
        })
    }

    fn next_collection_object(&self, cursor: &mut CollectionCursor) -> Result<Option<Id>> {
        if cursor.phase > 3 {
            return Err(Error::invalid("invalid collection cursor phase"));
        }
        if let Some(current) = &cursor.current {
            return Ok(Some(current.clone()));
        }
        let condition = match cursor.phase {
            0 => "state IN ('retired','pending-deletion')",
            1 => "kind='checkpoint' AND state IN ('preparing','published')",
            2 => {
                "kind IN ('build-stage','migration-stage','checkpoint-stage') AND state IN ('preparing','published')"
            }
            3 => "kind='generation' AND state IN ('preparing','published')",
            _ => unreachable!(),
        };
        self.read(|connection| {
            let candidate: Option<(String, u64)> = connection.query_row(
                &format!("SELECT id,use_sequence FROM objects WHERE {condition} AND use_sequence<=?3
                  AND (use_sequence>?2 OR (use_sequence=?2 AND id>?1)) ORDER BY use_sequence,id LIMIT 1"),
                params![cursor.after.as_ref().map_or("", Id::as_str), sql_integer(cursor.after_use)?,
                    sql_integer(cursor.through_use.ok_or_else(|| Error::invalid("collection traversal has no high-water mark"))?)?],
                |row| Ok((row.get(0)?, super::catalog::unsigned(row, 1)?)),
            ).optional()?;
            candidate.map(|(id, sequence)| {
                cursor.current_use = Some(sequence);
                Id::parse(id)
            }).transpose()
        })
    }

    /// Saves the pass's progress and, when `finished`, its result. The first
    /// terminal outcome wins: before the pass reserves, recovery may resolve a
    /// cancelled receipt with an error, which this returns instead of saving.
    /// The reservation keeps recovery away once the pass holds it.
    fn save_collection_progress(
        &self,
        operation: &Id,
        progress: &mut CollectionProgress,
        finished: bool,
    ) -> Result<()> {
        let next = self.transaction(|transaction| {
            let encoded: String = transaction.query_row(
                "SELECT record FROM operations WHERE id=?1",
                [operation.as_str()],
                |row| row.get(0),
            )?;
            let mut record: OperationRecord = serde_json::from_str(&encoded)?;
            if let Some(error) = record.error {
                return Err(serde_json::from_value::<Error>(error)?);
            }
            if let Some(result) = record.result {
                return Ok(serde_json::from_value(result)?);
            }
            let mut next = progress.clone();
            if record.cancelled {
                next.cancelled = true;
                next.verification_context_retained = false;
            }
            record.progress = serde_json::to_value(&next)?;
            if next.retired > 0 || next.removed > 0 || next.logical_bytes_reclaimed > 0 {
                record.committed_state = CommitState::Committed;
            }
            record.state = if next.cancelled {
                OperationState::Cancelled
            } else if finished {
                OperationState::Completed
            } else {
                OperationState::Preparing
            };
            if finished {
                record.result = Some(serde_json::to_value(&next)?);
            }
            Self::save_operation(transaction, &record)?;
            Ok(next)
        })?;
        *progress = next;
        Ok(())
    }

    /// Execute one bounded, resumable pass. Replaying the operation returns its saved result.
    pub fn collect_pass(
        self: &Arc<Self>,
        operation: &Id,
        request: &CollectionRequest,
    ) -> Result<CollectionProgress> {
        let prior = self.operation(operation)?;
        if prior.kind != "collection" || prior.request != serde_json::to_value(request)? {
            return Err(Error::invalid(
                "collection request differs from its accepted operation",
            ));
        }
        if let Some(result) = prior.result {
            return Ok(serde_json::from_value(result)?);
        }
        if let Some(error) = prior.error {
            return Err(serde_json::from_value(error)?);
        }
        let observation = self.observe_pass(super::diagnostics::Kind::Collection)?;
        let result = self
            .collect_pass_inner(operation, request)
            .map_err(|error| self.operation_error(operation, error));
        observation.collection(&result)?;
        result
    }

    fn collect_pass_inner(
        self: &Arc<Self>,
        operation: &Id,
        request: &CollectionRequest,
    ) -> Result<CollectionProgress> {
        let _receipt = self.hold_operation(operation)?;
        let _activity = ActivityGuard::acquire(&self.directory)?;
        let prior = self.operation(operation)?;
        if let Some(result) = prior.result {
            return Ok(serde_json::from_value(result)?);
        }
        if prior.kind != "collection" {
            return Err(Error::invalid("operation is not a collection pass"));
        }
        if prior.request != serde_json::to_value(request)? {
            return Err(Error::invalid(
                "collection request differs from its accepted operation",
            ));
        }
        let policy = self.policy()?;
        if policy.version != request.policy_version {
            return Err(Error::stale_version(policy.version));
        }
        let allocation = self.allocation()?;
        if allocation.version != request.allocation_version {
            return Err(Error::stale_version(allocation.version));
        }
        request.bounds.validate(&policy.policy.collection)?;
        if request.protect.len() > MAX_PROTECTED_ROOTS {
            return Err(Error::invalid("collection protects too many roots"));
        }
        let budget = Duration::from_millis(request.bounds.max_duration_ms);
        // Resolving protected roots touches the filesystem, so it counts
        // against the pass budget and stops on cancellation. It runs before
        // the verifier lock and reservation so neither is held across it.
        // Waiting for the reservation itself is not charged to the pass.
        let resolving = Instant::now();
        let resolution_deadline = resolving
            .checked_add(budget)
            .ok_or_else(|| Error::invalid("collection deadline overflow"))?;
        let mut cancelled = false;
        let protected = super::views::reusable_generations(self, &request.protect, || {
            cancelled = self.operation(operation)?.cancelled;
            Ok(!cancelled && Instant::now() < resolution_deadline)
        })?;
        let resolution = resolving.elapsed();
        let mut cursor = request.cursor.clone().unwrap_or_default();
        let mut progress: CollectionProgress = if prior
            .progress
            .as_object()
            .is_some_and(|value| value.is_empty())
        {
            CollectionProgress::default()
        } else {
            serde_json::from_value(prior.progress)?
        };
        if let Some(next) = &progress.next {
            cursor = next.clone();
        }
        progress.cancelled |= cancelled;
        // A pass cancelled or out of budget before it holds the verifier and a
        // reservation finishes without them and leaves the cursor where it
        // was, including when resolving the last protected root spent the
        // budget or saw the cancellation.
        let unreserved = |mut progress: CollectionProgress, cursor| {
            progress.next = Some(cursor);
            progress.elapsed_nanos = Some(
                u64::try_from(resolution.as_nanos())
                    .map_err(|_| Error::corrupt("collection duration overflow"))?,
            );
            progress.elapsed_budget_exceeded = Some(resolution > budget);
            progress.verification_context_retained = false;
            self.save_collection_progress(operation, &mut progress, true)?;
            Ok(progress)
        };
        let Some(protected) = protected.filter(|_| !progress.cancelled && resolution < budget)
        else {
            return unreserved(progress, cursor);
        };
        let mut verification = match self.active_verification() {
            Ok(verification) => verification,
            Err(_) if self.operation(operation)?.cancelled => {
                return unreserved(progress, cursor);
            }
            Err(error) => return Err(error),
        };
        let permit = match self.reserve(
            operation,
            None,
            super::WorkRequest {
                allocation_version: allocation.version,
                staging_bytes: 0,
                private_bytes: super::work::COLLECTION_PRIVATE_BYTES
                    - if verification.context.is_some() {
                        super::verification::MEMORY_BYTES
                    } else {
                        0
                    },
                slots: 1,
            },
        ) {
            Ok(permit) => permit,
            Err(_) if self.operation(operation)?.cancelled => {
                return unreserved(progress, cursor);
            }
            Err(error) => return Err(error),
        };
        let start = Instant::now();
        let deadline = start
            .checked_add(budget.saturating_sub(resolution))
            .ok_or_else(|| Error::invalid("collection deadline overflow"))?;
        let revision =
            self.read(|connection| {
                Ok(connection.query_row(
                    "SELECT revision FROM state WHERE singleton=1",
                    [],
                    |row| super::catalog::unsigned(row, 0),
                )?)
            })?;
        if cursor.through_use.is_some_and(|through| through > revision) {
            return Err(Error::invalid(
                "collection high-water mark exceeds the catalog revision",
            ));
        }
        cursor.through_use.get_or_insert(revision);
        let mut complete = false;
        while Instant::now() < deadline
            && progress.examined < request.bounds.max_examined
            && progress.removed < request.bounds.max_removed
            && progress.pages < request.bounds.max_pages
            && progress.logical_bytes_reclaimed < request.bounds.max_delete_bytes
        {
            if self.operation(operation)?.cancelled {
                progress.cancelled = true;
                break;
            }
            let current_policy = self.policy()?;
            let current_allocation = self.allocation()?;
            if current_policy.version != request.policy_version
                || current_allocation.version != request.allocation_version
            {
                return Err(Error::stale_version(
                    if current_policy.version != request.policy_version {
                        current_policy.version
                    } else {
                        current_allocation.version
                    },
                )
                .committed(if progress.retired > 0 {
                    CommitState::Committed
                } else {
                    CommitState::NotCommitted
                })
                .operation(operation.to_string()));
            }
            if cursor.current.is_none() {
                progress.pages += 1;
            }
            let Some(id) = self.next_collection_object(&mut cursor)? else {
                if cursor.phase == 3 {
                    complete = true;
                    break;
                }
                cursor.phase += 1;
                cursor.after = None;
                cursor.after_use = 0;
                continue;
            };
            progress.examined += 1;
            cursor.current = Some(id.clone());
            match self.object(&id) {
                Ok(object) => {
                    cursor.current_use.get_or_insert(object.use_sequence);
                }
                Err(error) if error.category == ErrorCategory::CacheEvicted => {
                    cursor.current = None;
                    cursor.after_use = cursor.current_use.take().ok_or_else(|| Error::new(
                        ErrorCategory::RecoveryRequired, "collection-cursor-object-evicted",
                        "the old cursor has no ordering evidence; start a new collection traversal",
                    ))?;
                    cursor.after = Some(id);
                    continue;
                }
                Err(error) => return Err(error),
            }
            progress.next = Some(cursor.clone());
            self.save_collection_progress(operation, &mut progress, false)?;
            if progress.cancelled {
                break;
            }
            let result = self.collect_object(
                &id,
                &mut super::verification::Pass {
                    request,
                    protected: &protected,
                    progress: &mut progress,
                    permit: &permit,
                    deadline,
                    cursor_lifetime: Duration::from_millis(policy.policy.work.cursor_lifetime_ms),
                    context: &mut verification.context,
                },
            );
            match result {
                Ok(true) => {
                    if verification
                        .context
                        .as_ref()
                        .is_some_and(|context| context.object() == &id)
                    {
                        verification.context.take();
                    }
                    cursor.current = None;
                    cursor.after_use = cursor
                        .current_use
                        .take()
                        .ok_or_else(|| Error::corrupt("collection ordering evidence missing"))?;
                    cursor.after = Some(id);
                }
                Ok(false) => break,
                Err(error) => {
                    // Another traversal may own a retained proof for a different
                    // object; only this object's context is invalidated here.
                    if verification
                        .context
                        .as_ref()
                        .is_some_and(|context| context.object() == &id)
                    {
                        verification.context.take();
                        progress.verification_restarts += 1;
                    }
                    if error.category == ErrorCategory::Cancelled {
                        progress.cancelled = true;
                        break;
                    }
                    if error.reason_code == "collection-journal-update"
                        || (matches!(error.category, ErrorCategory::CorruptMetadata)
                            && error.reason_code == "catalog-io")
                    {
                        return Err(error.operation(operation.to_string()));
                    }
                    progress.skipped += 1;
                    let deferred = error.category == ErrorCategory::Busy
                        && error.retryable
                        && error.reason_code == "control-verifier-active";
                    // Another traversal's unexpired proof is skipped like an
                    // object with active readers; that traversal finishes it.
                    let retained_elsewhere = error.category == ErrorCategory::Busy
                        && error.reason_code == "member-verifier-retained";
                    progress.errors += u32::from(!deferred && !retained_elsewhere);
                    if progress.details.len() < policy.policy.work.page_objects as usize {
                        progress.details.push(CollectionSkip {
                            object: id.clone(),
                            reasons: vec![error.reason_code.clone()],
                            error: if retained_elsewhere {
                                None
                            } else {
                                Some(serde_json::to_value(&error)?)
                            },
                        });
                    } else {
                        progress.omitted_skip_details += 1;
                    }
                    if deferred {
                        break;
                    }
                    if !retained_elsewhere {
                        self.collection_transaction(
                            operation,
                            &mut progress,
                            |transaction, _progress| {
                                let mut object = object_row(transaction, &id)?;
                                object.error = Some(serde_json::to_value(&error)?);
                                save_object(transaction, &mut object)
                            },
                        )?;
                    }
                    cursor.current = None;
                    cursor.after_use = cursor
                        .current_use
                        .take()
                        .ok_or_else(|| Error::corrupt("collection ordering evidence missing"))?;
                    cursor.after = Some(id);
                }
            }
        }
        // The single verification slot may hold another traversal's proof;
        // report and discard only the context this traversal will resume.
        let owned = !complete
            && verification
                .context
                .as_ref()
                .is_some_and(|context| cursor.current.as_ref() == Some(context.object()));
        progress.next = if complete { None } else { Some(cursor) };
        let elapsed = start.elapsed() + resolution;
        progress.elapsed_nanos = Some(
            u64::try_from(elapsed.as_nanos())
                .map_err(|_| Error::corrupt("collection duration overflow"))?,
        );
        progress.elapsed_budget_exceeded = Some(elapsed > budget);
        if progress.cancelled && owned {
            verification.context.take();
        }
        progress.verification_context_retained = owned && !progress.cancelled;
        self.fault(
            super::faults::Point::CollectionBeforeComplete,
            Some(operation),
        )?;
        self.save_collection_progress(operation, &mut progress, true)?;
        if progress.cancelled && owned {
            verification.context.take();
        }
        Ok(progress)
    }

    fn collect_object(&self, id: &Id, pass: &mut super::verification::Pass<'_>) -> Result<bool> {
        let operation = pass.permit.operation_id().clone();
        let operation = &operation;
        let bounds = &pass.request.bounds;
        let object = self.object(id)?;
        if object.state == ObjectState::Removed {
            return Ok(true);
        }
        if object.state == ObjectState::PendingDeletion
            && self.finish_missing_container(operation, &object, pass.progress, pass.permit)?
        {
            return Ok(true);
        }
        let _guard = match exclusive_guard(self, &object) {
            Ok(guard) => guard,
            Err(error)
                if error.category == ErrorCategory::Busy
                    && error.reason_code == "object-readers-active" =>
            {
                pass.progress.skipped += 1;
                if pass.progress.details.len() < self.policy()?.policy.work.page_objects as usize {
                    pass.progress.details.push(CollectionSkip {
                        object: id.clone(),
                        reasons: vec![error.reason_code],
                        error: None,
                    });
                } else {
                    pass.progress.omitted_skip_details += 1;
                }
                // A reader's pin outlives a page (an inventory cursor holds it
                // until the cursor expires). Pause on this object's own proof
                // so the next pass resumes it; once the proof expires the
                // object is skipped like any other.
                return Ok(!pass
                    .context
                    .as_ref()
                    .is_some_and(|context| context.current_for(id, pass.request)));
            }
            Err(error) => return Err(error),
        };
        let mut object = self.object(id)?;
        let mut eligibility = self.eligibility_locked(&object, true)?;
        // Withdrawn objects are not reusable, so only published generations
        // are kept. Matching by key also keeps a generation published for a
        // protected key after the roots resolved.
        if object.state == ObjectState::Published
            && object.kind == ObjectKind::Generation
            && object
                .generation
                .as_ref()
                .is_some_and(|key| pass.protected.contains(key))
        {
            eligibility.eligible = false;
            eligibility.reasons.push("protected-for-attach".into());
        }
        if !eligibility.eligible {
            pass.progress.skipped += 1;
            if pass.progress.details.len() < self.policy()?.policy.work.page_objects as usize {
                pass.progress.details.push(CollectionSkip {
                    object: id.clone(),
                    reasons: eligibility.reasons,
                    error: None,
                });
            } else {
                pass.progress.omitted_skip_details += 1;
            }
            return Ok(true);
        }
        // The single verification slot cannot verify this object's members
        // while it keeps another traversal's proof, so leave the object
        // untouched rather than withdrawing it without deleting anything.
        if pass
            .context
            .as_ref()
            .is_some_and(|context| context.retained_for_other(id, pass.request))
        {
            return Err(Error::busy("member-verifier-retained"));
        }
        let directory = checked_directory(self, &object)?;
        if !matches!(
            object.state,
            ObjectState::Retired | ObjectState::PendingDeletion
        ) {
            self.collection_transaction(operation, pass.progress, |transaction, progress| {
                let references: bool = transaction.query_row(
                    "SELECT EXISTS(SELECT 1 FROM refs WHERE target=?1)",
                    [id.as_str()],
                    |row| row.get(0),
                )?;
                if references {
                    return Err(Error::busy("reference-acquired-before-retirement"));
                }
                object = object_row(transaction, id)?;
                object.state = ObjectState::Retired;
                save_object(transaction, &mut object)?;
                // Withdrawal precedes release of the checkpoint's generation reference.
                if object.kind == ObjectKind::Checkpoint {
                    transaction.execute(
                        "DELETE FROM refs WHERE source_kind='checkpoint' AND source_id=?1",
                        [id.as_str()],
                    )?;
                }
                progress.retired += 1;
                Ok(())
            })?;
            self.fault(super::faults::Point::ObjectWithdrawn, Some(operation))?;
        }
        if object.state == ObjectState::Retired {
            self.collection_transaction(operation, pass.progress, |transaction, _progress| {
                object.state = ObjectState::PendingDeletion;
                save_object(transaction, &mut object)
            })?;
            self.fault(super::faults::Point::ObjectPendingDeletion, Some(operation))?;
        }
        loop {
            if Instant::now() >= pass.deadline
                || pass.progress.pages >= bounds.max_pages
                || pass.progress.logical_bytes_reclaimed >= bounds.max_delete_bytes
            {
                return Ok(false);
            }
            if self.operation(operation)?.cancelled {
                pass.progress.cancelled = true;
                return Ok(false);
            }
            pass.recheck(self)?;
            pass.progress.pages += 1;
            let member: Option<FileRecord> = self.read(|connection| {
                let record: Option<String> = connection.query_row(
                    "SELECT record FROM members WHERE object_id=?1 AND json_extract(record,'$.removed')=0
                     ORDER BY (name='object.json'),name LIMIT 1",
                    [id.as_str()], |row| row.get(0),
                ).optional()?;
                record.map(|record| Ok(serde_json::from_str(&record)?)).transpose()
            })?;
            let Some(member) = member else {
                break;
            };
            if !self.delete_member(&object, &directory, member, pass)? {
                return Ok(false);
            }
        }
        let expected = directory.identity()?;
        drop(directory);
        self.fault(super::faults::Point::ObjectBeforeRemove, Some(operation))?;
        pass.recheck(self)?;
        self.objects
            .remove_child(id.as_str(), &expected)
            .map_err(|error| {
                if error.source_io_kind() == Some(std::io::ErrorKind::DirectoryNotEmpty) {
                    Error::new(
                        ErrorCategory::Incompatible,
                        "unknown-object-entries",
                        "unregistered entries were preserved in the owned container",
                    )
                } else {
                    error
                }
            })?;
        self.fault(super::faults::Point::ObjectAfterRemove, Some(operation))?;
        // Catalog withdrawal already forbids new readers. Close our own handle
        // before confirming Windows has physically removed its lock file.
        drop(_guard);
        self.remove_owned_control_with_permit("guards", &format!("{id}.lock"), Some(pass.permit))?;
        self.fault(super::faults::Point::GuardAfterRemove, Some(operation))?;
        self.collection_transaction(operation, pass.progress, |transaction, progress| {
            object.state = ObjectState::Removed;
            object.logical_bytes = 0;
            object.allocated_bytes = Measurement::Observed { value: 0 };
            object.error = None;
            save_object(transaction, &mut object)?;
            progress.removed += 1;
            Ok(())
        })?;
        self.fault(super::faults::Point::ObjectRemoved, Some(operation))?;
        Ok(true)
    }

    fn finish_missing_container(
        &self,
        operation: &Id,
        object: &ObjectRecord,
        progress: &mut CollectionProgress,
        permit: &Arc<super::WorkPermit>,
    ) -> Result<bool> {
        match self.objects.child(object.id.as_str()) {
            Ok(_) => return Ok(false),
            Err(error) if error.source_io_kind() == Some(std::io::ErrorKind::NotFound) => {}
            Err(error) => return Err(error),
        }
        let outstanding = self.read(|connection| {
            Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM members WHERE object_id=?1 AND json_extract(record,'$.removed')=0)
                 OR EXISTS(SELECT 1 FROM refs WHERE target=?1)",
                [object.id.as_str()], |row| row.get::<_, bool>(0),
            )?)
        })?;
        if outstanding || object.logical_bytes != 0 {
            return Err(Error::corrupt(
                "missing pending-deletion container has unconfirmed members or references",
            ));
        }
        let name = format!("{}.lock", object.id);
        match self.open_control(&self.guards, &name, true) {
            Ok(file) => {
                let expected = object
                    .guard_identity
                    .as_ref()
                    .ok_or_else(|| Error::corrupt("guard identity missing"))?;
                if &FileIdentity::of(&file)? != expected {
                    return Err(Error::corrupt("recovery guard identity differs"));
                }
                fs2::FileExt::try_lock_exclusive(&file)
                    .map_err(|error| lock_error(error, "recovery-reader-active"))?;
                drop(file);
                self.remove_owned_control_with_permit("guards", &name, Some(permit))?;
            }
            Err(error) if error.source_io_kind() == Some(std::io::ErrorKind::NotFound) => {
                self.remove_owned_control_with_permit("guards", &name, Some(permit))?;
            }
            Err(error) => return Err(error),
        }
        self.collection_transaction(operation, progress, |transaction, progress| {
            let mut object = object_row(transaction, &object.id)?;
            object.state = ObjectState::Removed;
            object.allocated_bytes = Measurement::Observed { value: 0 };
            object.error = None;
            save_object(transaction, &mut object)?;
            progress.recovered_objects += 1;
            progress.removed += 1;
            Ok(())
        })?;
        Ok(true)
    }

    fn progress_in_transaction(
        transaction: &rusqlite::Transaction<'_>,
        operation: &Id,
        progress: &CollectionProgress,
    ) -> Result<()> {
        let encoded: String = transaction.query_row(
            "SELECT record FROM operations WHERE id=?1",
            [operation.as_str()],
            |row| row.get(0),
        )?;
        let mut record: OperationRecord = serde_json::from_str(&encoded)?;
        record.progress = serde_json::to_value(progress)?;
        record.committed_state = CommitState::Committed;
        Self::save_operation(transaction, &record)
    }

    fn collection_transaction<T>(
        &self,
        operation: &Id,
        progress: &mut CollectionProgress,
        change: impl FnOnce(&rusqlite::Transaction<'_>, &mut CollectionProgress) -> Result<T>,
    ) -> Result<T> {
        let mut next = progress.clone();
        let result = self
            .transaction(|transaction| {
                let result = change(transaction, &mut next)?;
                Self::progress_in_transaction(transaction, operation, &next)?;
                Ok(result)
            })
            .map_err(|mut error| {
                error.detail = format!(
                    "collection catalog transition ({}): {}",
                    error.reason_code, error.detail
                );
                error.reason_code = "collection-journal-update".into();
                error.operation_id = Some(operation.to_string());
                error
            })?;
        *progress = next;
        Ok(result)
    }

    fn delete_member(
        &self,
        object: &ObjectRecord,
        directory: &Directory,
        mut member: FileRecord,
        pass: &mut super::verification::Pass<'_>,
    ) -> Result<bool> {
        let operation = pass.permit.operation_id().clone();
        let operation = &operation;
        let seal = member.seal.as_ref().ok_or_else(|| {
            Error::new(
                ErrorCategory::RecoveryRequired,
                "member-content-unsealed",
                "producer content proof is missing",
            )
        })?;
        seal.validate()?;
        if member.pending_length.is_some() != member.pending_manifest.is_some()
            || member
                .pending_manifest
                .is_some_and(|manifest| manifest != seal.manifest)
        {
            return Err(Error::new(
                ErrorCategory::RecoveryRequired,
                "deletion-intent-unauthenticated",
                "a deletion intent without matching producer authentication cannot be recovered",
            ));
        }
        let exists = match directory.observe_file(&member.name) {
            Ok(_) => true,
            Err(error)
                if member.pending_length == Some(0)
                    && error.source_io_kind() == Some(std::io::ErrorKind::NotFound) =>
            {
                false
            }
            Err(error) => return Err(error),
        };
        let mut verification = pass.context.take();
        if let Some(context) = verification.as_mut()
            && !context.matches(&object.id, &member, pass.request)
        {
            pass.progress.verification_restarts += 1;
            if !context.rebind(directory, &object.id, &member, pass)? {
                verification.take();
            }
        }
        if exists {
            if verification.is_none() {
                verification = Some(super::verification::Verification::new(
                    directory, &object.id, &member, pass,
                )?);
            }
            let ready = verification
                .as_mut()
                .expect("existing member owns a verifier")
                .page(self, directory, pass)
                .inspect_err(|_| {
                    pass.progress.verification_restarts += 1;
                })?;
            if !ready || Instant::now() >= pass.deadline {
                *pass.context = verification;
                return Ok(pass.progress.pages < pass.request.bounds.max_pages
                    && pass.progress.verification_bytes < pass.request.bounds.max_delete_bytes
                    && Instant::now() < pass.deadline);
            }
        } else {
            verification.take();
        }
        pass.recheck(self)?;
        let current = verification
            .as_ref()
            .map_or(0, |context| context.current_length);
        let mut recovered = !exists;
        if let Some(target) = member.pending_length
            && current < member.logical_bytes
        {
            if current != target {
                return Err(Error::corrupt(
                    "deletion outcome differs from its exact journaled length",
                ));
            }
            recovered = true;
        }
        if !recovered {
            let context = verification
                .as_ref()
                .ok_or_else(|| Error::corrupt("existing member has no authenticated handle"))?;
            context.check(directory)?;
            let remaining =
                pass.request.bounds.max_delete_bytes - pass.progress.logical_bytes_reclaimed;
            let chunk = self.policy()?.policy.collection.chunk_bytes.min(remaining);
            // A fully verified member that fits the remaining budget is unlinked in one
            // step; chunked tail truncation is only needed for larger members.
            let target = if current <= remaining {
                0
            } else {
                current
                    .saturating_sub(chunk)
                    .div_ceil(super::authentication::BLOCK_BYTES as u64)
                    .checked_mul(super::authentication::BLOCK_BYTES as u64)
                    .ok_or_else(|| {
                        Error::corrupt("authentication-aligned deletion length overflow")
                    })?
            };
            if target >= current && current != 0 {
                return Err(Error::pressure(
                    "collection-byte-bound-below-authentication-block",
                ));
            }
            member.allocated_bytes = allocated_bytes(&context.native.file)?;
            member.pending_length = Some(target);
            member.pending_manifest = Some(seal.manifest);
            self.collection_transaction(operation, pass.progress, |transaction, _progress| {
                transaction.execute(
                    "UPDATE members SET record=?3 WHERE object_id=?1 AND name=?2",
                    params![object.id.as_str(), member.name, text(&member)?],
                )?;
                Ok(())
            })?;
            self.fault(super::faults::Point::MemberIntentSaved, Some(operation))?;
        }
        let before = member.logical_bytes;
        let target = member
            .pending_length
            .ok_or_else(|| Error::corrupt("deletion intent is absent"))?;
        let after;
        let after_allocation;
        let after_change;
        let removed;
        if !recovered {
            self.fault(super::faults::Point::MemberBeforeIo, Some(operation))?;
            pass.recheck(self)?;
            let context = verification
                .as_mut()
                .ok_or_else(|| Error::corrupt("destructive step lost its authenticated handle"))?;
            context.check(directory)?;
            if target != 0 {
                context.native.file.set_len(target)?;
                context.native.file.sync_all()?;
                let retained = context
                    .after_truncation(directory, target)
                    .map_err(|error| error.committed(CommitState::Unknown))?;
                self.fault(super::faults::Point::MemberAfterIo, Some(operation))?;
                context
                    .check(directory)
                    .map_err(|error| error.committed(CommitState::Unknown))?;
                after = context.native.file.metadata()?.len();
                if after != target {
                    return Err(Error::corrupt(
                        "truncate did not reach its journaled length",
                    ));
                }
                removed = false;
                after_allocation = allocated_bytes(&context.native.file)?;
                after_change = super::storage::file_change(&context.native.file)?;
                if !retained {
                    verification.take();
                    pass.progress.verification_restarts += 1;
                }
            } else {
                directory.unlink_verified_file(
                    &member.name,
                    &member.identity,
                    &context.native.file,
                )?;
                context
                    .native
                    .after_unlink()
                    .map_err(|error| error.committed(CommitState::Unknown))?;
                self.fault(super::faults::Point::MemberAfterIo, Some(operation))?;
                context
                    .native
                    .check()
                    .map_err(|error| error.committed(CommitState::Unknown))?;
                if FileIdentity::of(&context.native.file)? != member.identity
                    || super::Ownership::after_unlink(&context.native.file)? != member.ownership
                {
                    return Err(Error::new(
                        ErrorCategory::StaleIdentity,
                        "member-modified",
                        "identity or ownership changed during unlink",
                    )
                    .committed(CommitState::Unknown));
                }
                verification.take();
                directory.confirm_unlinked_file(&member.name)?;
                after = 0;
                removed = true;
                after_allocation = Measurement::Observed { value: 0 };
                after_change = member.change;
            }
        } else {
            if let Some(context) = &verification {
                context.check(directory)?;
            }
            after = current;
            removed = !exists;
            after_allocation = match &verification {
                Some(context) => allocated_bytes(&context.native.file)?,
                None => Measurement::Observed { value: 0 },
            };
            after_change = verification
                .as_ref()
                .map(|context| super::storage::file_change(&context.native.file))
                .transpose()?
                .unwrap_or(member.change);
        }
        let logical = before
            .checked_sub(after)
            .ok_or_else(|| Error::corrupt("file grew after withdrawal"))?;
        let allocated = match (&member.allocated_bytes, &after_allocation) {
            (Measurement::Observed { value: before }, Measurement::Observed { value: after })
                if before >= after =>
            {
                Some(before - after)
            }
            _ => None,
        };
        member.logical_bytes = after;
        member.change = after_change;
        member.allocated_bytes = after_allocation;
        member.pending_length = None;
        member.pending_manifest = None;
        member.removed = removed;
        member.credited_logical_bytes = member
            .credited_logical_bytes
            .checked_add(logical)
            .ok_or_else(|| Error::corrupt("deletion credit overflow"))?;
        if let Some(allocated) = allocated {
            member.credited_allocated_bytes = member
                .credited_allocated_bytes
                .checked_add(allocated)
                .ok_or_else(|| Error::corrupt("allocation credit overflow"))?;
        }
        self.collection_transaction(operation, pass.progress, |transaction, progress| {
            self.fault(super::faults::Point::MemberBeforeCredit, Some(operation))?;
            let mut object = object_row(transaction, &object.id)?;
            object.logical_bytes = object
                .logical_bytes
                .checked_sub(logical)
                .ok_or_else(|| Error::corrupt("object deletion accounting underflow"))?;
            match (&mut object.allocated_bytes, allocated) {
                (Measurement::Observed { value }, Some(amount)) if *value >= amount => {
                    *value -= amount
                }
                _ => {
                    object.allocated_bytes = Measurement::Unavailable {
                        reason: "deletion-allocation-not-fully-observed".into(),
                    }
                }
            }
            object.error = None;
            transaction.execute(
                "UPDATE members SET record=?3 WHERE object_id=?1 AND name=?2",
                params![object.id.as_str(), member.name, text(&member)?],
            )?;
            save_object(transaction, &mut object)?;
            if recovered {
                progress.recovered_logical_bytes = progress
                    .recovered_logical_bytes
                    .checked_add(logical)
                    .ok_or_else(|| Error::corrupt("recovery accounting overflow"))?;
                if let Some(allocated) = allocated {
                    progress.recovered_allocated_bytes = progress
                        .recovered_allocated_bytes
                        .checked_add(allocated)
                        .ok_or_else(|| Error::corrupt("recovery allocation accounting overflow"))?;
                } else {
                    progress.allocation_measurement_unavailable = true;
                }
            } else {
                progress.logical_bytes_reclaimed = progress
                    .logical_bytes_reclaimed
                    .checked_add(logical)
                    .ok_or_else(|| Error::corrupt("pass deletion accounting overflow"))?;
                if let Some(allocated) = allocated {
                    progress.allocated_bytes_reclaimed = progress
                        .allocated_bytes_reclaimed
                        .checked_add(allocated)
                        .ok_or_else(|| Error::corrupt("pass allocation accounting overflow"))?;
                } else {
                    progress.allocation_measurement_unavailable = true;
                }
            }
            Ok(())
        })?;
        self.fault(super::faults::Point::MemberAfterCredit, Some(operation))?;
        if let Some(context) = &mut verification {
            // Credited truncation is activity on the retained proof, even with no new proof pages.
            context.expires = pass.verification_expiry()?;
        }
        *pass.context = verification;
        Ok(true)
    }
}
