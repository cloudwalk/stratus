//! In-memory storage implementations.

use stratus_metrics::timed;

use crate::eth::executor::State;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::types::state::Complete;
use crate::eth::storage::StorageError;
use crate::eth::storage::permanent::RocksPermanentStorage;
#[cfg(feature = "metrics")]
use crate::eth::storage::stratus_storage::label;
use crate::eth::storage::temporary::inmemory::transaction::InmemoryTransactionTemporaryStorage;
use crate::eth::storage::temporary::journal::JournalRecord;
use crate::eth::storage::temporary::journal::RollingJournal;
use crate::eth::types::Account;
use crate::eth::types::Address;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
#[cfg(feature = "dev")]
use crate::eth::types::Bytes;
use crate::eth::types::Hash;
#[cfg(feature = "dev")]
use crate::eth::types::Nonce;
use crate::eth::types::PendingBlock;
use crate::eth::types::Slot;
use crate::eth::types::SlotIndex;
use crate::eth::types::TransactionStage;
use crate::eth::types::UnixTime;
#[cfg(feature = "dev")]
use crate::eth::types::Wei;

mod transaction;

#[derive(Debug)]
pub struct InMemoryTemporaryStorage {
    pub transaction_storage: InmemoryTransactionTemporaryStorage,
}

impl InMemoryTemporaryStorage {
    pub fn new(block_number: BlockNumber, parent_hash: Hash) -> Self {
        Self {
            transaction_storage: InmemoryTransactionTemporaryStorage::new(block_number, parent_hash),
        }
    }

    /// Creates the temporary storage at the pending block number derived from the permanent
    /// storage.
    pub fn from_perm_storage(perm_storage: &RocksPermanentStorage) -> anyhow::Result<Self> {
        tracing::info!("creating temporary storage");
        let latest_block = perm_storage.read_block(crate::eth::rpc::BlockFilter::Latest)?;
        let mined_block_number = perm_storage.read_mined_block_number();
        let pending_block_number = if !perm_storage.has_genesis()? && mined_block_number == BlockNumber::ZERO {
            BlockNumber::ZERO
        } else {
            mined_block_number + 1
        };

        Ok(Self::new(pending_block_number, latest_block.map(|block| block.hash()).unwrap_or_default()))
    }

    pub fn read_pending_block_header(&self) -> BlockInfo {
        self.transaction_storage.read_pending_block_header()
    }

    pub fn set_pending_header(&self, number: BlockNumber, timestamp: UnixTime) {
        self.transaction_storage.set_pending_header(number, timestamp);
    }

    pub fn save_pending_execution(&self, tx: TransactionExecution, state: State<Complete>, journal_record: Option<&JournalRecord>) -> Result<(), StorageError> {
        self.transaction_storage.save_pending_execution(tx, state, journal_record)
    }

    pub fn read_pending_executions(&self) -> Vec<TransactionExecution> {
        self.transaction_storage.read_pending_executions()
    }

    pub fn start_journal(&self) {
        self.transaction_storage.start_journal();
    }

    pub fn finish_pending_block(&self, hash_override: Option<Hash>) -> (PendingBlock, State<Complete>) {
        self.transaction_storage.finish_pending_block(hash_override)
    }

    pub fn set_committed_block_hash(&self, block_hash: Hash) {
        self.transaction_storage.set_committed_block_hash(block_hash);
    }

    #[timed(storage_read_transaction, labels(storage = label::TEMP, hit = result.is_some(), success = true))]
    pub fn read_transaction(&self, hash: Hash) -> Option<TransactionStage> {
        self.transaction_storage.read_transaction(hash)
    }

    pub fn read_account(&self, address: Address) -> Option<Account> {
        self.transaction_storage.read_account(address)
    }

    pub fn read_slot(&self, address: Address, index: SlotIndex) -> Option<Slot> {
        self.transaction_storage.read_slot(address, index)
    }

    #[cfg(feature = "dev")]
    pub fn save_slot(&self, address: Address, slot: Slot) -> anyhow::Result<(), StorageError> {
        self.transaction_storage.save_slot(address, slot)
    }

    #[cfg(feature = "dev")]
    pub fn save_account_nonce(&self, address: Address, nonce: Nonce) -> anyhow::Result<(), StorageError> {
        self.transaction_storage.save_account_nonce(address, nonce)
    }

    #[cfg(feature = "dev")]
    pub fn save_account_balance(&self, address: Address, balance: Wei) -> anyhow::Result<(), StorageError> {
        self.transaction_storage.save_account_balance(address, balance)
    }

    #[cfg(feature = "dev")]
    pub fn save_account_code(&self, address: Address, code: Bytes) -> anyhow::Result<(), StorageError> {
        self.transaction_storage.save_account_code(address, code)
    }

    #[cfg(feature = "dev")]
    pub fn reset(&self, parent_hash: Hash) {
        self.transaction_storage.reset(parent_hash);
    }
}

// -----------------------------------------------------------------------------
// Inner State
// -----------------------------------------------------------------------------

#[derive(Debug)]
pub struct InMemoryTemporaryStorageState {
    /// Block that is being mined.
    pub block: PendingBlock,

    /// Last state of accounts and slots. Can be recreated from the executions inside the pending block.
    pub state: State<Complete>,

    pub journal: Option<RollingJournal>,
}

impl InMemoryTemporaryStorageState {
    pub fn new(block_number: BlockNumber, parent_hash: Hash, with_journal: bool) -> Self {
        let block = PendingBlock::new_at_now(block_number, parent_hash);
        let journal = with_journal.then(|| Self::create_journal(block.header)).flatten();

        Self {
            block,
            state: State::default(),
            journal,
        }
    }

    pub fn create_journal(header: BlockInfo) -> Option<RollingJournal> {
        RollingJournal::create(header)
            .inspect_err(|err| tracing::error!(?err, "journal failed to create, temp state will be created without it"))
            .ok()
    }

    pub fn reset(&mut self, parent_hash: Hash) {
        self.block = PendingBlock::new_at_now(1.into(), parent_hash);
        self.state = State::default();
    }
}
