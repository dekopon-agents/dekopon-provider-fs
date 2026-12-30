use std::cell::Cell;

use dekopon_provider_sdk::provider::workspace::{
    EntryStat, Expect, File, Listing, Op as WorkspaceOp, PoolUsage, StageFrom, StagedFile,
    StorageError,
};
use dekopon_provider_sdk::provider::{Storage, Workspace};

use crate::error::{FsError, Op};

/// The bytes one invocation reads: the broker's default `maxReadBytesPerInvocation`.
pub const READ_LIMIT: u64 = 16 * 1024 * 1024;
/// The bytes one invocation writes, its path included: the broker's default
/// `maxWriteBytesPerInvocation`.
pub const WRITE_LIMIT: u64 = 16 * 1024 * 1024;
/// The workspace calls one invocation makes: the broker's default `maxHostCallsPerInvocation`.
pub const CALL_LIMIT: u32 = 4_096;
/// One read or write call: the broker's default `maxReadBytesPerCall`.
pub const CHUNK: u32 = 256 * 1024;
const LIST_ENTRIES: u32 = 1_024;

/// The workspace calls `fs` makes. The provider runs on `Storage<Workspace>`; tests run it on an
/// in-memory tree.
pub trait Pool {
    type File;
    type Staged;
    fn open(&self, path: &str) -> Result<Self::File, StorageError>;
    fn file_stat(&self, file: &Self::File) -> Result<EntryStat, StorageError>;
    fn read_at(&self, file: &Self::File, offset: u64, max: u32) -> Result<Vec<u8>, StorageError>;
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError>;
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError>;
    /// Starts an empty staged file for `path`.
    fn stage(&self, path: &str) -> Result<Self::Staged, StorageError>;
    fn write_at(&self, file: &Self::Staged, offset: u64, bytes: &[u8]) -> Result<(), StorageError>;
    /// Queues the staged bytes to land at their path when the invocation succeeds, if the path
    /// then holds what `expect` says.
    fn commit(&self, file: Self::Staged, expect: Expect<&Self::File>) -> Result<(), StorageError>;
    fn discard(&self, file: Self::Staged);
    fn create_directory(&self, path: &str) -> Result<(), StorageError>;
    fn remove(&self, path: &str) -> Result<(), StorageError>;
    /// One batch of operations to apply together when the invocation succeeds.
    fn queue(&self, ops: &[WorkspaceOp]) -> Result<(), StorageError>;
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError>;
    fn usage(&self) -> PoolUsage;
}

impl Pool for Storage<Workspace> {
    type File = File;
    type Staged = StagedFile;
    fn open(&self, path: &str) -> Result<File, StorageError> {
        Self::open(self, path)
    }
    fn file_stat(&self, file: &File) -> Result<EntryStat, StorageError> {
        file.stat()
    }
    fn read_at(&self, file: &File, offset: u64, max: u32) -> Result<Vec<u8>, StorageError> {
        file.read_at(offset, max)
    }
    fn stat(&self, path: &str) -> Result<Option<EntryStat>, StorageError> {
        Self::stat(self, path)
    }
    fn list(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, StorageError> {
        Self::list(self, dir, cursor, LIST_ENTRIES)
    }
    fn stage(&self, path: &str) -> Result<StagedFile, StorageError> {
        Self::stage(self, path, StageFrom::Empty)
    }
    fn write_at(&self, file: &StagedFile, offset: u64, bytes: &[u8]) -> Result<(), StorageError> {
        file.write_at(offset, bytes)
    }
    // `commit`, never `publish`: a committed write lands only when the invocation succeeds.
    fn commit(&self, file: StagedFile, expect: Expect<&File>) -> Result<(), StorageError> {
        file.commit(expect)
    }
    fn discard(&self, file: StagedFile) {
        file.discard();
    }
    fn create_directory(&self, path: &str) -> Result<(), StorageError> {
        Self::create_directory(self, path)
    }
    fn remove(&self, path: &str) -> Result<(), StorageError> {
        Self::remove(self, path)
    }
    fn queue(&self, ops: &[WorkspaceOp]) -> Result<(), StorageError> {
        Self::queue(self, ops)
    }
    fn rename(&self, from: &str, to: &str) -> Result<(), StorageError> {
        Self::rename(self, from, to)
    }
    fn usage(&self) -> PoolUsage {
        Self::usage(self)
    }
}

/// A pool whose calls and bytes are counted, so a command stops with its own message before the
/// host's per-invocation budgets fail the invocation.
pub(crate) struct Counted<'a, P> {
    pub(crate) pool: &'a P,
    op: Op,
    calls: Cell<u32>,
    read: Cell<u64>,
}

impl<'a, P: Pool> Counted<'a, P> {
    pub(crate) const fn new(pool: &'a P, op: Op) -> Self {
        Self {
            pool,
            op,
            calls: Cell::new(0),
            read: Cell::new(0),
        }
    }

    /// Counts one call on `path`, refusing it past the call budget.
    pub(crate) fn call(&self, path: &str) -> Result<(), FsError> {
        let calls = self.calls.get();
        if calls >= CALL_LIMIT {
            return Err(FsError::TooManyCalls {
                op: self.op,
                path: path.to_owned(),
            });
        }
        self.calls.set(calls + 1);
        Ok(())
    }

    pub(crate) fn failed(&self, path: &str, error: StorageError) -> FsError {
        FsError::workspace(self.op, path, error.failure)
    }

    pub(crate) const fn op(&self) -> Op {
        self.op
    }

    /// The bytes this invocation may still read.
    pub(crate) fn read_left(&self) -> u64 {
        READ_LIMIT.saturating_sub(self.read.get())
    }

    pub(crate) fn read_at(
        &self,
        file: &P::File,
        path: &str,
        offset: u64,
        max: u32,
    ) -> Result<Vec<u8>, FsError> {
        self.call(path)?;
        let chunk = self
            .pool
            .read_at(file, offset, max)
            .map_err(|error| self.failed(path, error))?;
        self.read.set(self.read.get() + chunk.len() as u64);
        Ok(chunk)
    }

    pub(crate) fn stat(&self, path: &str) -> Result<Option<EntryStat>, FsError> {
        self.call(path)?;
        self.pool
            .stat(path)
            .map_err(|error| self.failed(path, error))
    }

    /// Like the SDK's queue_batched, but count the usage lookup and each batch against our limit.
    pub(crate) fn queue_removals(&self, root: &str, paths: Vec<String>) -> Result<(), FsError> {
        self.call(root)?;
        let limit = self.pool.usage().max_call_bytes;
        let queue = |ops: &[WorkspaceOp]| {
            self.call(root)?;
            self.pool.queue(ops).map_err(|error| {
                FsError::workspace(self.op, error.path.trim_start_matches('/'), error.failure)
            })
        };
        let mut batch = Vec::new();
        let mut bytes = 0;
        for path in paths.into_iter().rev() {
            let cost = path.len() as u64;
            if bytes + cost > limit && !batch.is_empty() {
                queue(&batch)?;
                batch.clear();
                bytes = 0;
            }
            batch.push(WorkspaceOp::remove_any(path));
            bytes += cost;
        }
        queue(&batch)
    }

    pub(crate) fn page(&self, dir: &str, cursor: Option<&str>) -> Result<Listing, FsError> {
        self.call(dir)?;
        self.pool
            .list(dir, cursor)
            .map_err(|error| self.failed(dir, error))
    }

    /// Every page of a directory, one page at a time.
    pub(crate) fn pages<E: From<FsError>>(
        &self,
        dir: &str,
        mut page: impl FnMut(Listing) -> Result<(), E>,
    ) -> Result<(), E> {
        let mut cursor: Option<String> = None;
        loop {
            let listing = self.page(dir, cursor.as_deref())?;
            let next = listing.next_cursor.clone();
            page(listing)?;
            match next {
                Some(next) => cursor = Some(next),
                None => return Ok(()),
            }
        }
    }
}
