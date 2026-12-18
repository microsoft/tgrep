// Copyright (c) Microsoft Corporation. All rights reserved.

use super::authentication::{
    BLOCK_BYTES, Block, IO_BYTES, MemberSeal, hash_block, manifest_hasher,
};
use super::authentication_native::NativeFile;
use super::storage::Directory;
use super::{
    CollectionProgress, CollectionRequest, Error, ErrorCategory, FileIdentity, FileRecord, Id,
    Namespace, Ownership, Result, WorkPermit,
};
use rusqlite::params;
use std::collections::VecDeque;
use std::io::{Read, Seek, SeekFrom};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

/// Producer proof rows fetched per catalog read.
const PROOF_BLOCKS: usize = 256;
/// Content bytes verified between native evidence checks. Every page still
/// begins and ends with a full native and catalog check; pages only amortize
/// those checks (each reopens the member by name) over more sequential reads.
pub(super) const PAGE_BYTES: u64 = 4 * 1024 * 1024;
const PAGE_BLOCKS: u64 = PAGE_BYTES / BLOCK_BYTES as u64;
pub(super) const MEMORY_BYTES: u64 = super::authentication_native::SETUP_MEMORY
    + super::storage::SECURITY_BYTES as u64
    + IO_BYTES as u64
    + (PROOF_BLOCKS * std::mem::size_of::<Block>()) as u64
    + 16 * 1024;

/// Exclusive use of the single verification slot. The slot may hold another
/// traversal's resumable proof, so releasing it keeps whatever it holds; the
/// paths that invalidate a proof discard it explicitly.
pub(super) struct Active<'a> {
    pub(super) context: MutexGuard<'a, Option<Verification>>,
    owner: &'a AtomicBool,
}

impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.owner.store(false, Ordering::Release);
    }
}

pub(super) struct Pass<'a> {
    pub(super) request: &'a CollectionRequest,
    /// Generation keys the request's protected roots would reuse.
    pub(super) protected: &'a std::collections::HashSet<crate::generations::GenerationKey>,
    pub(super) progress: &'a mut CollectionProgress,
    pub(super) permit: &'a Arc<WorkPermit>,
    pub(super) deadline: Instant,
    pub(super) cursor_lifetime: Duration,
    pub(super) context: &'a mut Option<Verification>,
}

impl Pass<'_> {
    pub(super) fn verification_expiry(&self) -> Result<Instant> {
        Instant::now()
            .checked_add(self.cursor_lifetime)
            .ok_or_else(|| Error::invalid("verification expiry overflow"))
    }

    pub(super) fn recheck(&self, namespace: &Namespace) -> Result<()> {
        self.permit.check_now()?;
        let policy = namespace.policy()?.version;
        let allocation = namespace.allocation()?.version;
        if policy != self.request.policy_version {
            return Err(Error::stale_version(policy));
        }
        if allocation != self.request.allocation_version {
            return Err(Error::stale_version(allocation));
        }
        Ok(())
    }
}

pub(super) struct Verification {
    pub(super) native: NativeFile,
    object: Id,
    name: String,
    identity: FileIdentity,
    ownership: Ownership,
    seal: MemberSeal,
    pub(super) current_length: u64,
    policy_version: u64,
    allocation_version: u64,
    pub(super) expires: Instant,
    next_block: u64,
    partial: usize,
    partial_hash: blake3::Hasher,
    manifest: blake3::Hasher,
    pending: VecDeque<Block>,
    buffer: Box<[u8]>,
    complete: bool,
    _memory: super::memory::RetainedMemory,
}

fn proof_error(detail: &str) -> Error {
    Error::new(
        ErrorCategory::CorruptMetadata,
        "member-content-proof-invalid",
        detail,
    )
}

fn modified(detail: &str) -> Error {
    Error::new(ErrorCategory::StaleIdentity, "member-modified", detail)
}

pub(super) fn check_native_member(
    native: &NativeFile,
    directory: &Directory,
    name: &str,
    identity: &FileIdentity,
    ownership: &Ownership,
    length: u64,
) -> Result<()> {
    native.check()?;
    if FileIdentity::of(&native.file)? != *identity
        || native.file.metadata()?.len() != length
        || Ownership::capture(&native.file)? != *ownership
        || directory.observe_file(name)?.identity != *identity
    {
        return Err(modified(
            "native identity, length, ownership or directory entry changed during verification",
        ));
    }
    native.check()
}

fn proof_page(
    namespace: &Namespace,
    object: &Id,
    name: &str,
    next_block: u64,
) -> Result<VecDeque<Block>> {
    let mut pending = VecDeque::with_capacity(PROOF_BLOCKS);
    namespace.read(|connection| {
        let mut statement = connection.prepare(
            "SELECT block_index,length,substr(digest,1,33) FROM member_seals
             WHERE object_id=?1 AND name=?2 AND block_index>=?3 ORDER BY block_index LIMIT ?4",
        )?;
        let mut rows = statement.query(params![
            object.as_str(),
            name,
            super::catalog::sql_integer(next_block)?,
            PROOF_BLOCKS as u32
        ])?;
        while let Some(row) = rows.next()? {
            let digest: Vec<u8> = row.get(2)?;
            pending.push_back(Block {
                index: super::catalog::unsigned(row, 0)?,
                length: row.get(1)?,
                digest: digest.try_into().map_err(|_| {
                    proof_error("digest length differs from the authentication format")
                })?,
            });
        }
        Ok(())
    })?;
    if pending.is_empty() {
        return Err(proof_error("a required producer proof row is missing"));
    }
    Ok(pending)
}

#[cfg(windows)]
pub(super) fn member_authentication_deadline(
    namespace: &Namespace,
    permit: Option<&Arc<WorkPermit>>,
) -> Result<Instant> {
    if let Some(permit) = permit {
        return Ok(permit.deadline());
    }
    Instant::now()
        .checked_add(Duration::from_millis(
            namespace.policy()?.policy.work.operation_timeout_ms,
        ))
        .ok_or_else(|| Error::invalid("member authentication deadline overflow"))
}

#[cfg(windows)]
pub(super) fn authenticate_complete_member(
    namespace: &Namespace,
    directory: &Directory,
    object: &Id,
    member: &FileRecord,
    permit: Option<&Arc<WorkPermit>>,
) -> Result<NativeFile> {
    let seal = member.seal.as_ref().ok_or_else(|| {
        Error::new(
            ErrorCategory::RecoveryRequired,
            "member-content-unsealed",
            "complete producer-intended content proof is absent",
        )
    })?;
    seal.validate()?;
    if member.producer_open
        || member.removed
        || member.pending_length.is_some()
        || member.pending_manifest.is_some()
        || member.credited_logical_bytes != 0
        || member.credited_allocated_bytes != 0
        || member.logical_bytes != seal.length
    {
        return Err(modified("member is not an intact closed producer output"));
    }
    let deadline = member_authentication_deadline(namespace, permit)?;
    let check_work = || -> Result<()> {
        if let Some(permit) = permit {
            return permit.check();
        }
        if Instant::now() >= deadline {
            return Err(Error::new(
                ErrorCategory::Deadline,
                "member-authentication-deadline",
                "complete member authentication exceeded its work deadline",
            ));
        }
        Ok(())
    };
    let check = |native: &NativeFile| {
        check_native_member(
            native,
            directory,
            &member.name,
            &member.identity,
            &member.ownership,
            member.logical_bytes,
        )
    };
    check_work()?;
    let native = NativeFile::open(directory, &member.name)?;
    check(&native)?;
    let mut next_block = 0_u64;
    let mut manifest = manifest_hasher();
    let mut buffer = [0_u8; BLOCK_BYTES];
    let mut pending = VecDeque::new();
    while next_block < seal.blocks {
        check_work()?;
        check(&native)?;
        let start = next_block
            .checked_mul(BLOCK_BYTES as u64)
            .ok_or_else(|| proof_error("proof block offset overflow"))?;
        let end = next_block.saturating_add(PAGE_BLOCKS).min(seal.blocks);
        let length = seal
            .length
            .min(end.saturating_mul(BLOCK_BYTES as u64))
            .saturating_sub(start);
        // Read-ahead stops at this page, so every hashed byte follows the
        // page's opening native evidence check.
        let mut reader = std::io::BufReader::with_capacity(IO_BYTES, (&native.file).take(length));
        while next_block < end {
            if pending.is_empty() {
                pending = proof_page(namespace, object, &member.name, next_block)?;
            }
            let block = pending
                .pop_front()
                .ok_or_else(|| proof_error("proof page is empty"))?;
            let start = next_block
                .checked_mul(BLOCK_BYTES as u64)
                .ok_or_else(|| proof_error("proof block offset overflow"))?;
            let expected = seal.length.saturating_sub(start).min(BLOCK_BYTES as u64);
            if block.index != next_block || u64::from(block.length) != expected || expected == 0 {
                return Err(proof_error(
                    "producer proof is missing, reordered or has a different block length",
                ));
            }
            let bytes = &mut buffer[..block.length as usize];
            reader.read_exact(bytes)?;
            if blake3::hash(bytes).as_bytes() != &block.digest {
                return Err(modified(
                    "current payload differs from producer-intended content",
                ));
            }
            hash_block(&mut manifest, &block);
            next_block += 1;
        }
        drop(reader);
        namespace.fault(
            super::faults::Point::MemberVerificationPage,
            permit.map(|permit| permit.operation_id()),
        )?;
        check(&native)?;
    }
    let extra: bool = namespace.read(|connection| Ok(connection.query_row(
        "SELECT EXISTS(SELECT 1 FROM member_seals WHERE object_id=?1 AND name=?2 AND block_index>=?3)",
        params![object.as_str(), member.name, super::catalog::sql_integer(seal.blocks)?],
        |row| row.get(0),
    )?))?;
    if extra || manifest.finalize().as_bytes() != &seal.manifest {
        return Err(proof_error(
            "complete producer manifest differs from the immutable proof rows",
        ));
    }
    namespace.fault(
        super::faults::Point::MemberVerified,
        permit.map(|permit| permit.operation_id()),
    )?;
    check_work()?;
    check(&native)?;
    Ok(native)
}

impl Verification {
    pub(super) fn new(
        directory: &Directory,
        object: &Id,
        member: &FileRecord,
        pass: &Pass<'_>,
    ) -> Result<Self> {
        let seal = member
            .seal
            .clone()
            .ok_or_else(|| proof_error("complete producer proof is absent"))?;
        seal.validate()?;
        if member.producer_open
            || member.removed
            || member
                .logical_bytes
                .checked_add(member.credited_logical_bytes)
                != Some(seal.length)
        {
            return Err(proof_error(
                "member inventory is not a sealed retained prefix",
            ));
        }
        let memory = pass.permit.memory(MEMORY_BYTES)?.retain(0)?;
        let native = NativeFile::open(directory, &member.name)?;
        let current_length = native.file.metadata()?.len();
        let authorized_pending = member
            .pending_length
            .filter(|_| member.pending_manifest == Some(seal.manifest));
        if current_length != member.logical_bytes
            && !authorized_pending.is_some_and(|target| target != 0 && target == current_length)
        {
            return Err(modified(
                "member length differs from its sealed inventory and authenticated pending target",
            ));
        }
        if current_length > seal.length
            || (current_length != seal.length && !current_length.is_multiple_of(BLOCK_BYTES as u64))
        {
            return Err(proof_error(
                "retained length is not an original authentication block boundary",
            ));
        }
        let result = Self {
            native,
            object: object.clone(),
            name: member.name.clone(),
            identity: member.identity.clone(),
            ownership: member.ownership.clone(),
            seal,
            current_length,
            policy_version: pass.request.policy_version,
            allocation_version: pass.request.allocation_version,
            expires: pass.verification_expiry()?,
            next_block: 0,
            partial: 0,
            partial_hash: blake3::Hasher::new(),
            manifest: manifest_hasher(),
            pending: VecDeque::with_capacity(PROOF_BLOCKS),
            buffer: vec![0; IO_BYTES].into_boxed_slice(),
            complete: false,
            _memory: memory,
        };
        result.check(directory)?;
        Ok(result)
    }

    pub(super) fn matches(
        &self,
        object: &Id,
        member: &FileRecord,
        request: &CollectionRequest,
    ) -> bool {
        self.same_member(object, member) && self.current(request)
    }

    pub(super) fn object(&self) -> &Id {
        &self.object
    }

    /// Whether this context is `object`'s unexpired, still-valid proof.
    pub(super) fn current_for(&self, object: &Id, request: &CollectionRequest) -> bool {
        self.object == *object && self.current(request)
    }

    /// Whether this context is another object's unexpired, still-valid proof.
    /// Another traversal may resume it, so replacing it would discard work.
    pub(super) fn retained_for_other(&self, object: &Id, request: &CollectionRequest) -> bool {
        self.object != *object && self.current(request)
    }

    fn current(&self, request: &CollectionRequest) -> bool {
        self.policy_version == request.policy_version
            && self.allocation_version == request.allocation_version
            && self.expires > Instant::now()
    }

    fn same_member(&self, object: &Id, member: &FileRecord) -> bool {
        self.object == *object
            && self.name == member.name
            && self.identity == member.identity
            && self.ownership == member.ownership
            && member.seal.as_ref() == Some(&self.seal)
            && (self.current_length == member.logical_bytes
                || member.pending_length == Some(self.current_length))
    }

    pub(super) fn rebind(
        &mut self,
        directory: &Directory,
        object: &Id,
        member: &FileRecord,
        pass: &Pass<'_>,
    ) -> Result<bool> {
        if !self.same_member(object, member) || self.expires <= Instant::now() {
            return Ok(false);
        }
        self.check(directory)?;
        self.reset_proof();
        self.policy_version = pass.request.policy_version;
        self.allocation_version = pass.request.allocation_version;
        self.expires = pass.verification_expiry()?;
        Ok(true)
    }

    fn reset_proof(&mut self) {
        self.complete = false;
        self.next_block = 0;
        self.partial = 0;
        self.partial_hash.reset();
        self.manifest = manifest_hasher();
        self.pending.clear();
    }

    pub(super) fn check(&self, directory: &Directory) -> Result<()> {
        check_native_member(
            &self.native,
            directory,
            &self.name,
            &self.identity,
            &self.ownership,
            self.current_length,
        )
    }

    fn refill(&mut self, namespace: &Namespace) -> Result<()> {
        if !self.pending.is_empty() {
            return Ok(());
        }
        self.pending = proof_page(namespace, &self.object, &self.name, self.next_block)?;
        Ok(())
    }

    pub(super) fn page(
        &mut self,
        namespace: &Namespace,
        directory: &Directory,
        pass: &mut Pass<'_>,
    ) -> Result<bool> {
        pass.recheck(namespace)?;
        self.check(directory)?;
        if self.complete {
            return Ok(true);
        }
        let mut read = 0_u64;
        let mut blocks = 0_u64;
        let allowance = pass
            .request
            .bounds
            .max_delete_bytes
            .saturating_sub(pass.progress.verification_bytes)
            .min(PAGE_BYTES);
        pass.progress.verification_pages += 1;
        // Read-ahead never outlives this page, so every hashed byte was read
        // after the page's opening native evidence check.
        let mut buffered_at = 0_u64;
        let mut buffered = 0_usize;
        let mut position = None;
        while self.next_block < self.seal.blocks && blocks < PAGE_BLOCKS {
            if Instant::now() >= pass.deadline {
                break;
            }
            self.refill(namespace)?;
            let block = self
                .pending
                .front()
                .ok_or_else(|| proof_error("proof page is empty"))?;
            let start = self
                .next_block
                .checked_mul(BLOCK_BYTES as u64)
                .ok_or_else(|| proof_error("proof block offset overflow"))?;
            let expected = self
                .seal
                .length
                .saturating_sub(start)
                .min(BLOCK_BYTES as u64);
            if block.index != self.next_block
                || u64::from(block.length) != expected
                || expected == 0
            {
                return Err(proof_error(
                    "producer proof is missing, reordered or has a different block length",
                ));
            }
            if start < self.current_length {
                if allowance == read {
                    break;
                }
                let count =
                    ((block.length as usize - self.partial) as u64).min(allowance - read) as usize;
                let offset = start + self.partial as u64;
                if offset < buffered_at || offset + count as u64 > buffered_at + buffered as u64 {
                    // The block lies within `current_length`, so this
                    // read always covers at least `count` bytes.
                    let length = (self.current_length - offset)
                        .min(allowance - read)
                        .min(IO_BYTES as u64) as usize;
                    if position != Some(offset) {
                        self.native.file.seek(SeekFrom::Start(offset))?;
                    }
                    self.native.file.read_exact(&mut self.buffer[..length])?;
                    position = Some(offset + length as u64);
                    buffered_at = offset;
                    buffered = length;
                }
                let at = (offset - buffered_at) as usize;
                self.partial_hash.update(&self.buffer[at..at + count]);
                self.partial += count;
                read += count as u64;
                pass.progress.verification_bytes += count as u64;
                if self.partial != block.length as usize {
                    break;
                }
                if self.partial_hash.finalize().as_bytes() != &block.digest {
                    return Err(modified(
                        "current payload differs from producer-intended content",
                    ));
                }
            }
            hash_block(&mut self.manifest, block);
            self.partial_hash.reset();
            self.partial = 0;
            self.pending.pop_front();
            self.next_block += 1;
            blocks += 1;
            pass.progress.proof_rows_verified += 1;
        }
        namespace.fault(
            super::faults::Point::MemberVerificationPage,
            Some(pass.permit.operation_id()),
        )?;
        self.check(directory)?;
        pass.recheck(namespace)?;
        self.expires = pass.verification_expiry()?;
        if self.next_block == self.seal.blocks {
            let extra: bool = namespace.read(|connection| Ok(connection.query_row(
                "SELECT EXISTS(SELECT 1 FROM member_seals WHERE object_id=?1 AND name=?2 AND block_index>=?3)",
                params![self.object.as_str(), self.name, super::catalog::sql_integer(self.seal.blocks)?],
                |row| row.get(0),
            )?))?;
            if extra || self.manifest.finalize().as_bytes() != &self.seal.manifest {
                return Err(proof_error(
                    "complete producer manifest differs from the immutable proof rows",
                ));
            }
            self.complete = true;
            namespace.fault(
                super::faults::Point::MemberVerified,
                Some(pass.permit.operation_id()),
            )?;
            self.check(directory)?;
            return Ok(true);
        }
        Ok(false)
    }

    pub(super) fn after_truncation(&mut self, directory: &Directory, length: u64) -> Result<bool> {
        if self.native.file.metadata()?.len() != length
            || FileIdentity::of(&self.native.file)? != self.identity
            || Ownership::capture(&self.native.file)? != self.ownership
            || directory.observe_file(&self.name)?.identity != self.identity
        {
            return Err(modified(
                "native member identity, ownership or length changed during destructive I/O",
            ));
        }
        let retained = self.native.after_truncation()?;
        self.current_length = length;
        if !retained {
            self.reset_proof();
        }
        self.check(directory)?;
        Ok(retained)
    }
}

impl Namespace {
    pub(super) fn verification_scratch(&self, bytes: u64) -> Result<super::memory::RetainedMemory> {
        self.memory.retain_unreserved(bytes, 0, |memory| {
            self.fault(super::faults::Point::VerificationMemoryAdmission, None)?;
            self.read(|connection| {
                let encoded: String = connection.query_row(
                    "SELECT policy FROM state WHERE singleton=1",
                    [],
                    |row| row.get(0),
                )?;
                let policy: super::Policy = serde_json::from_str(&encoded)?;
                let allocation = super::work::allocation_row(connection)?;
                memory.unreserved_capacity(
                    connection,
                    policy
                        .work
                        .private_work_bytes
                        .min(allocation.private_work_bytes),
                )
            })
        })
    }

    pub(super) fn active_verification(&self) -> Result<Active<'_>> {
        // Only a traversal or an inventory check makes the slot busy. Other
        // observers lock the cache only momentarily and without I/O, so a
        // traversal waits for them instead of failing.
        if self
            .verifying
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Err(Error::busy("member-verifier-active"));
        }
        let owner = &self.verifying;
        let context = match self.verification.lock() {
            Ok(context) => context,
            Err(_) => {
                owner.store(false, Ordering::Release);
                return Err(Error::corrupt("member verification cache poisoned"));
            }
        };
        Ok(Active { context, owner })
    }

    /// Claims the slot without waiting, for work that does I/O under the
    /// cache lock but must not block a traversal behind that I/O.
    pub(super) fn try_active_verification(&self) -> Result<Option<Active<'_>>> {
        if self
            .verifying
            .compare_exchange(false, true, Ordering::Acquire, Ordering::Relaxed)
            .is_err()
        {
            return Ok(None);
        }
        let owner = &self.verifying;
        match self.verification.try_lock() {
            Ok(context) => Ok(Some(Active { context, owner })),
            Err(TryLockError::WouldBlock) => {
                owner.store(false, Ordering::Release);
                Ok(None)
            }
            Err(TryLockError::Poisoned(_)) => {
                owner.store(false, Ordering::Release);
                Err(Error::corrupt("member verification cache poisoned"))
            }
        }
    }

    pub(super) fn discard_idle_verification(&self, expired_only: bool) -> Result<bool> {
        if self.verifying.load(Ordering::Acquire) {
            return Ok(false);
        }
        let mut cache = match self.verification.try_lock() {
            Ok(cache) => cache,
            Err(TryLockError::WouldBlock) => return Ok(false),
            Err(TryLockError::Poisoned(_)) => {
                return Err(Error::corrupt("member verification cache poisoned"));
            }
        };
        if !expired_only
            || cache
                .as_ref()
                .is_some_and(|context| context.expires <= Instant::now())
        {
            cache.take();
        }
        Ok(true)
    }

    pub(super) fn verification_diagnostics(&self) -> Result<serde_json::Value> {
        self.discard_idle_verification(true)?;
        let active = serde_json::json!({
            "state": "active",
            "retained_contexts": super::Measurement::<u32>::Unavailable {
                reason: "active-verification-owner".into(),
            },
        });
        if self.verifying.load(Ordering::Acquire) {
            return Ok(active);
        }
        let cache = match self.verification.try_lock() {
            Ok(cache) => cache,
            Err(TryLockError::WouldBlock) => return Ok(active),
            Err(TryLockError::Poisoned(_)) => {
                return Err(Error::corrupt("member verification cache poisoned"));
            }
        };
        Ok(match cache.as_ref() {
            Some(context) => serde_json::json!({
                "state": "cached",
                "retained_contexts": super::Measurement::Observed { value: 1_u32 },
                "retained_capacity_bytes": MEMORY_BYTES,
                "object": context.object,
                "member": context.name,
                "current_length": context.current_length,
                "verified_prefix_bytes": (context.next_block * BLOCK_BYTES as u64)
                    .min(context.current_length) + context.partial as u64,
                "proof_rows_verified": context.next_block,
                "complete": context.complete,
                "idle_expiry_remaining_ms": context.expires.saturating_duration_since(Instant::now()).as_millis(),
            }),
            None => serde_json::json!({
                "state": "empty",
                "retained_contexts": super::Measurement::Observed { value: 0_u32 },
                "retained_capacity_bytes": 0,
            }),
        })
    }
}
