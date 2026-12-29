use std::fs;
use std::fs::File;
use std::io;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::SystemTime;
use std::time::UNIX_EPOCH;

use anyhow::Context;
use parking_lot::Condvar;
use parking_lot::Mutex;
use serde::Deserialize;

use crate::eth::storage::StorageError;
use crate::eth::storage::temporary::journal::record_file::RecordFile;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
use crate::eth::types::TransactionInput;
use crate::globals::DATABASE_PATH;

pub struct JournalBlock {
    pub header: BlockInfo,
    pub transactions: Vec<TransactionInput>,
}

/// A transaction input serialized as a journal entry.
///
/// Local transactions are encoded on the submitting thread so the transaction worker only copies the bytes.
#[derive(Debug)]
pub struct JournalRecord(Vec<u8>);

impl JournalRecord {
    pub fn encode(transaction: &TransactionInput) -> Result<Self, StorageError> {
        serde_json::to_vec(transaction).map(Self).map_err(journal_error)
    }
}

const JOURNAL_DIRECTORY: &str = "transaction-journal";

/// Directory inside the journal directory holding the journals left when recovery stops
pub(super) const UNRECOVERED_DIRECTORY: &str = "unrecovered";

pub(super) fn journal_directory() -> PathBuf {
    #[allow(clippy::expect_used)]
    DATABASE_PATH
        .get()
        .expect("permanent storage sets the database directory during its init")
        .join(JOURNAL_DIRECTORY)
}

fn journal_error(err: impl Into<anyhow::Error>) -> StorageError {
    StorageError::Journal { err: err.into() }
}

fn temporary_path(path: &Path) -> PathBuf {
    path.with_extension(format!("tmp.{}", std::process::id()))
}

fn sync_directory(path: &Path) -> io::Result<()> {
    File::open(path)?.sync_all()
}

/// Flushes pending journal records to durable storage without holding the pending block lock.
#[derive(Debug)]
pub struct JournalSyncHandle {
    file: File,
    journal_file: Arc<JournalFile>,
    durable: bool,
}

#[derive(Debug)]
struct JournalFile {
    path: PathBuf,
    syncs: Mutex<JournalFileSyncs>,
    syncs_finished: Condvar,
}

#[derive(Debug, Default)]
struct JournalFileSyncs {
    in_flight: usize,
    retired: bool,
    failed: bool,
}

impl JournalFile {
    fn new(path: PathBuf) -> Arc<Self> {
        Arc::new(Self {
            path,
            syncs: Mutex::new(JournalFileSyncs::default()),
            syncs_finished: Condvar::new(),
        })
    }

    fn sync_handle(self: &Arc<Self>, file: &RecordFile) -> Result<JournalSyncHandle, StorageError> {
        let file = file.try_clone().map_err(journal_error)?;
        self.syncs.lock().in_flight += 1;
        Ok(JournalSyncHandle {
            file,
            journal_file: Arc::clone(self),
            durable: false,
        })
    }

    fn retire(&self) -> Result<(), StorageError> {
        let mut syncs = self.syncs.lock();
        syncs.retired = true;
        if syncs.in_flight == 0 && !syncs.failed {
            Self::remove(&self.path)
        } else {
            Ok(())
        }
    }

    fn complete_sync(&self, durable: bool) {
        let remove = {
            let mut syncs = self.syncs.lock();
            syncs.in_flight = syncs.in_flight.saturating_sub(1);
            syncs.failed |= !durable;
            if syncs.in_flight == 0 {
                self.syncs_finished.notify_all();
            }
            syncs.retired && syncs.in_flight == 0 && !syncs.failed
        };

        if remove && let Err(err) = Self::remove(&self.path) {
            tracing::error!(?err, "failed to retire journal after sync");
        }
    }

    fn wait_for_syncs(&self) {
        let mut syncs = self.syncs.lock();
        while syncs.in_flight > 0 {
            self.syncs_finished.wait(&mut syncs);
        }
    }

    fn remove(path: &Path) -> Result<(), StorageError> {
        match fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(journal_error(err)),
        }
    }
}

impl JournalSyncHandle {
    /// Flushes the journal file to durable storage without holding the pending block lock.
    pub fn sync_all(&mut self) -> Result<(), StorageError> {
        self.file.sync_all().map_err(journal_error)?;
        self.durable = true;
        Ok(())
    }

    /// Marks the transaction as durable because its block reached permanent storage with sync writes enabled.
    pub fn mark_block_durable(&mut self) {
        self.durable = true;
    }
}

impl Drop for JournalSyncHandle {
    fn drop(&mut self) {
        self.journal_file.complete_sync(self.durable);
    }
}

/// Persists ordered transaction inputs until their block reaches durable permanent storage.
#[derive(Debug)]
pub struct TransactionJournal {
    pub(super) file: RecordFile,
    number: BlockNumber,
    journal_file: Arc<JournalFile>,
}

impl TransactionJournal {
    /// Creates the journal of a block
    pub fn create(header: BlockInfo) -> Result<Self, StorageError> {
        let directory = journal_directory();
        fs::create_dir_all(&directory).map_err(journal_error)?;
        let path = Self::path(header.number);
        let staging_path = temporary_path(&path);
        let mut file = RecordFile::create(&staging_path).map_err(journal_error)?;
        file.append(&serde_json::to_vec(&header).map_err(journal_error)?).map_err(journal_error)?;
        file.sync_all().map_err(journal_error)?;
        fs::rename(&staging_path, &path).map_err(journal_error)?;
        sync_directory(&directory).map_err(journal_error)?;
        Ok(Self {
            file,
            number: header.number,
            journal_file: JournalFile::new(path),
        })
    }

    /// Opens the journal of a block left on disk
    pub fn open(number: BlockNumber) -> Result<Self, StorageError> {
        let path = Self::path(number);
        let file = RecordFile::open(&path).map_err(journal_error)?;
        Ok(Self {
            file,
            number,
            journal_file: JournalFile::new(path),
        })
    }

    /// Returns the block number of the journaled block.
    pub fn number(&self) -> BlockNumber {
        self.number
    }

    pub(super) fn path(number: BlockNumber) -> PathBuf {
        journal_directory().join(format!("{:020}.journal", number.as_u64()))
    }

    pub fn append(&mut self, record: &JournalRecord) -> Result<(), StorageError> {
        self.file.append(&record.0).map_err(journal_error)
    }

    /// Returns a handle that flushes pending records to durable storage without holding the pending block lock.
    pub fn sync_handle(&self) -> Result<JournalSyncHandle, StorageError> {
        self.journal_file.sync_handle(&self.file)
    }

    /// Waits until every sync handle for this journal has completed.
    pub fn wait_for_syncs(&self) {
        self.journal_file.wait_for_syncs();
    }

    /// Reads the journaled block, with its transactions up to the first unreadable record.
    pub fn block(&mut self) -> anyhow::Result<JournalBlock> {
        let number = self.number;
        let mut records = serde_json::Deserializer::from_reader(&mut self.file);
        let header = BlockInfo::deserialize(&mut records).with_context(|| format!("journal header of block {number} is unreadable"))?;

        let transactions = records
            .into_iter::<TransactionInput>()
            .enumerate()
            .map_while(|(index, transaction)| {
                transaction
                    .inspect_err(|err| tracing::error!(?err, %number, index, "journal record is unreadable, replaying the transactions before it"))
                    .ok()
            })
            .collect();
        Ok(JournalBlock { header, transactions })
    }

    /// Removes the journal file from disk, deferring removal while sync handles are in flight.
    pub fn retire(self) -> Result<(), StorageError> {
        self.journal_file.retire()
    }

    fn retire_file(&self) -> Result<(), StorageError> {
        self.journal_file.retire()
    }

    /// Iterates over the journals on disk from the lowest block up to the first block without a journal.
    pub fn journaled_blocks() -> anyhow::Result<JournalIter> {
        let lowest = fs::read_dir(journal_directory())?
            .filter_map(|entry| Self::file_block_number(&entry.ok()?.path()))
            .min()
            .ok_or(anyhow::anyhow!("no journals found"))?;
        Ok(JournalIter { next: lowest })
    }

    /// Reads the block number encoded in a journal file name.
    fn file_block_number(path: &Path) -> Option<BlockNumber> {
        if path.extension().is_some_and(|ext| ext == "journal") {
            path.file_stem()?.to_str()?.parse::<u64>().ok().map(BlockNumber::from)
        } else {
            None
        }
    }
}

/// Journal of the pending block, removed once its block is durable in permanent storage.
#[derive(Debug)]
pub struct RollingJournal {
    pub(super) journal: TransactionJournal,
}

impl RollingJournal {
    /// Creates the journal of a block
    pub fn create(header: BlockInfo) -> Result<Self, StorageError> {
        TransactionJournal::create(header).map(|journal| Self { journal })
    }

    pub fn append(&mut self, record: &JournalRecord) -> Result<(), StorageError> {
        self.journal.append(record)
    }

    /// Returns a handle that flushes pending records to durable storage without holding the pending block lock.
    pub fn sync_handle(&self) -> Result<JournalSyncHandle, StorageError> {
        self.journal.sync_handle()
    }

    /// Waits until every sync handle for this journal has completed.
    pub fn wait_for_syncs(&self) {
        self.journal.wait_for_syncs();
    }

    /// Counts journal files for blocks newer than this journal's block.
    fn newer_journal_count(&self) -> usize {
        fs::read_dir(journal_directory())
            .map(|entries| {
                entries
                    .filter_map(Result::ok)
                    .filter(|entry| TransactionJournal::file_block_number(&entry.path()).is_some_and(|other| other > self.journal.number))
                    .count()
            })
            .unwrap_or(0)
    }
}

impl Drop for RollingJournal {
    /// Removes the journal file once journals for two later blocks exist: that pair is the committed
    /// latest block and the pending block, so this block is already durable in permanent storage.
    fn drop(&mut self) {
        if self.newer_journal_count() >= 2 {
            let _ = self
                .journal
                .retire_file()
                .inspect_err(|err| tracing::error!(?err, "failed to retire journal on drop"));
        }
    }
}

/// Iterator over consecutive journals, opening each one lazily, in block order, up to the first block without a journal.
pub struct JournalIter {
    next: BlockNumber,
}

impl Drop for JournalIter {
    /// Moves every journal left in the journal directory aside for review: recovery retires each journal it replays or
    /// finds already mined, so the journals left are the ones it failed to recover.
    fn drop(&mut self) {
        let Ok(entries) = fs::read_dir(journal_directory()) else { return };
        let directory = journal_directory().join(UNRECOVERED_DIRECTORY);
        let moved_at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();

        for path in entries.filter_map(|entry| Some(entry.ok()?.path())) {
            let Some(number) = TransactionJournal::file_block_number(&path) else {
                continue;
            };
            let destination = directory.join(format!("{:020}-{moved_at}.journal", number.as_u64()));
            match fs::create_dir_all(&directory).and_then(|()| fs::rename(&path, &destination)) {
                Ok(()) => tracing::error!(%number, ?destination, "journal set aside for review"),
                Err(err) => tracing::error!(?err, %number, "failed to set aside the journal"),
            }
        }
    }
}

impl Iterator for JournalIter {
    type Item = Result<TransactionJournal, StorageError>;

    fn next(&mut self) -> Option<Self::Item> {
        let number = self.next;
        if !TransactionJournal::path(number).exists() {
            return None;
        }
        self.next = number.next_block_number();
        Some(TransactionJournal::open(number))
    }
}
