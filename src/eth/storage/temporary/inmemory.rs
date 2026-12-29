//! In-memory temporary storage.

use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use parking_lot::RwLock;
use parking_lot::RwLockUpgradableReadGuard;
use parking_lot::RwLockWriteGuard;
use stratus_metrics::timed;

use crate::eth::executor::State;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::TransactionExecutionInput;
use crate::eth::executor::types::state::Complete;
#[cfg(feature = "dev")]
use crate::eth::executor::types::state::CompleteValue;
use crate::eth::storage::StorageError;
use crate::eth::storage::permanent::RocksPermanentStorage;
#[cfg(feature = "metrics")]
use crate::eth::storage::stratus_storage::label;
use crate::eth::storage::temporary::journal::JournalRecord;
use crate::eth::storage::temporary::journal::JournalSyncHandle;
use crate::eth::storage::temporary::journal::RollingJournal;
use crate::eth::types::Account;
use crate::eth::types::Address;
use crate::eth::types::Block;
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
use crate::eth::types::TransactionInput;
use crate::eth::types::TransactionStage;
use crate::eth::types::UnixTime;
#[cfg(feature = "dev")]
use crate::eth::types::UnixTimeNow;
#[cfg(feature = "dev")]
use crate::eth::types::Wei;

#[derive(Debug)]
pub struct InMemoryTemporaryStorage {
    pending_block: RwLock<InMemoryTemporaryStorageState<PendingBlock>>,
    latest_block: RwLock<InMemoryTemporaryStorageState<Arc<Block>>>,
    /// Serializes pending journal creation with pending block updates and transaction saves
    journal_creation_lock: RwLock<()>,
    /// Whether new pending blocks open a journal
    with_journal: AtomicBool,
}

impl InMemoryTemporaryStorage {
    pub fn new(block_number: BlockNumber, latest_block: Block) -> Self {
        Self {
            pending_block: RwLock::new(InMemoryTemporaryStorageState::<PendingBlock>::new(block_number, latest_block.hash(), false)),
            latest_block: RwLock::new(InMemoryTemporaryStorageState::<Arc<Block>>::new(latest_block, State::default(), None)),
            journal_creation_lock: RwLock::new(()),
            with_journal: AtomicBool::new(false),
        }
    }

    /// Creates the temporary storage at the pending block number derived from the permanent
    /// storage.
    pub fn from_perm_storage(perm_storage: &RocksPermanentStorage) -> anyhow::Result<Self> {
        tracing::info!("creating temporary storage");
        let latest_block = perm_storage
            .read_block(crate::eth::rpc::BlockFilter::Latest)?
            .expect("generis should already have been created at this point");

        Ok(Self::new(latest_block.number().next_block_number(), latest_block))
    }

    // -------------------------------------------------------------------------
    // Block number
    // -------------------------------------------------------------------------

    pub fn read_pending_block_header(&self) -> BlockInfo {
        let pending_block = self.pending_block.read();
        pending_block.block.header
    }

    pub fn set_pending_header(&self, number: BlockNumber, timestamp: UnixTime) {
        let _journal_creation_lock = self.journal_creation_lock.write();
        let mut pending_block = self.pending_block.write();
        pending_block.block.header.number = number;
        pending_block.block.header.timestamp = timestamp.into();
    }

    // -------------------------------------------------------------------------
    // Block and executions
    // -------------------------------------------------------------------------

    pub fn save_pending_execution(
        &self,
        tx: TransactionExecution,
        state: State<Complete>,
        journal_record: Option<&JournalRecord>,
    ) -> Result<Option<JournalSyncHandle>, StorageError> {
        let _journal_creation_lock = self.journal_creation_lock.read();
        let pending_block = self.pending_block.try_upgradable_read().ok_or(StorageError::TooLate)?;

        // check conflicts
        if tx.input != pending_block.block.header {
            let actual_input = tx.input.clone();
            let tx_input: TransactionInput = tx.into();
            let expected_input = TransactionExecutionInput::create(&tx_input, pending_block.block.header);
            return Err(StorageError::EvmInputMismatch {
                expected: Box::new(expected_input),
                actual: Box::new(actual_input),
            });
        }

        let mut pending_block = RwLockUpgradableReadGuard::<InMemoryTemporaryStorageState<PendingBlock>>::upgrade(pending_block);
        let journal_sync_handle = self.append_journal_record(&mut pending_block, journal_record)?;

        pending_block.state.merge(state);
        pending_block.block.push_transaction(tx);

        Ok(journal_sync_handle)
    }

    fn append_journal_record(
        &self,
        pending_block: &mut InMemoryTemporaryStorageState<PendingBlock>,
        journal_record: Option<&JournalRecord>,
    ) -> Result<Option<JournalSyncHandle>, StorageError> {
        if !self.with_journal.load(Ordering::Relaxed) {
            return Ok(None);
        }

        let record = journal_record.ok_or_else(|| StorageError::Journal {
            err: anyhow::anyhow!("journal record is missing for a journaled pending block"),
        })?;
        let journal = pending_block.journal.as_mut().ok_or_else(|| StorageError::Journal {
            err: anyhow::anyhow!("pending journal is unavailable"),
        })?;
        let sync_handle = journal.sync_handle()?;
        journal.append(record)?;

        Ok(Some(sync_handle))
    }

    pub fn read_pending_executions(&self) -> Vec<TransactionExecution> {
        self.pending_block.read().block.transactions.iter().map(|(_, tx)| tx.clone()).collect()
    }

    /// Waits until every journal sync for the latest block has completed.
    pub fn wait_for_journal_syncs(&self) {
        let latest = self.latest_block.read();
        if let Some(journal) = &latest.journal {
            journal.wait_for_syncs();
        }
    }

    /// Starts journaling the pending block and every block after it
    pub fn start_journal(&self) -> Result<(), StorageError> {
        let _journal_creation_lock = self.journal_creation_lock.write();
        let mut pending_block = self.pending_block.write();
        let journal = RollingJournal::create(pending_block.block.header)?;
        pending_block.journal = Some(journal);
        self.with_journal.store(true, Ordering::Relaxed);
        Ok(())
    }

    pub fn finish_pending_block(&self, hash_override: Option<Hash>) -> (Arc<Block>, State<Complete>) {
        let _journal_creation_lock = self.journal_creation_lock.write();
        let mut pending_block = self.pending_block.write();

        // This has to happen BEFORE creating the new state, because UnixTimeNow::default() may change the offset.
        #[cfg(feature = "dev")]
        if UnixTime::evm_set_next_block_timestamp_was_called() {
            pending_block.block.header.timestamp = UnixTimeNow::default();
        }

        let tx_root = pending_block.block.tx_root();
        let block_hash = hash_override.unwrap_or_else(|| pending_block.block.compute_hash(tx_root));

        let next_state = InMemoryTemporaryStorageState::<PendingBlock>::new(pending_block.block.header.number.next_block_number(), block_hash, false);
        let next_pending_header = next_state.block.header;

        let mut latest = self.latest_block.write();

        let next_latest = std::mem::replace(&mut *pending_block, next_state);

        drop(pending_block);

        let _retired = std::mem::replace(&mut *latest, next_latest.into_latest_state(block_hash, tx_root));

        let (finished_block, state) = {
            let latest = RwLockWriteGuard::<InMemoryTemporaryStorageState<Arc<Block>>>::downgrade(latest);
            (Arc::clone(&latest.block), latest.state.clone())
        };

        let journal = self
            .with_journal
            .load(Ordering::Relaxed)
            .then(|| InMemoryTemporaryStorageState::<PendingBlock>::create_journal(next_pending_header))
            .flatten();
        self.pending_block.write().journal = journal;

        (finished_block, state)
    }

    // i think this is used only for eth_transactionByHash and getTransactionReceipt so we dont really need to clone the entire execution
    #[timed(storage_read_transaction, labels(storage = label::TEMP, hit = result.is_some(), success = true))]
    pub fn read_transaction(&self, hash: Hash) -> Option<TransactionStage> {
        let pending = self.pending_block.read();
        if let Some(execution) = pending.block.transactions.get(&hash) {
            return Some(TransactionStage::Pending(execution.clone()));
        }

        let latest = self.latest_block.read();
        let mined = latest.block.transactions.get(&hash)?;
        Some(TransactionStage::Mined(mined.clone()))
    }

    // -------------------------------------------------------------------------
    // Accounts and Slots
    // -------------------------------------------------------------------------

    pub fn read_account(&self, address: Address) -> Option<Account> {
        match self.pending_block.read().state.accounts.get(&address) {
            Some(pending_account) => Some(pending_account.clone().to_account(address)),
            None => self
                .latest_block
                .read()
                .state
                .accounts
                .get(&address)
                .map(|account| account.clone().to_account(address)),
        }
    }

    pub fn read_slot(&self, address: Address, index: SlotIndex) -> Option<Slot> {
        match self.pending_block.read().state.slots.get(&(address, index)) {
            Some(pending_value) => Some(Slot::new(index, *pending_value.value())),
            None => self
                .latest_block
                .read()
                .state
                .slots
                .get(&(address, index))
                .map(|value| Slot::new(index, *value.value())),
        }
    }

    /// Retains only the addresses that are missing from both the pending and latest temporary states.
    ///
    /// Batched: each lock is acquired once for the whole key set, instead of once per key,
    /// to reduce contention with the executor.
    pub fn retain_missing_accounts(&self, addresses: &mut Vec<Address>) {
        let pending = self.pending_block.read();
        addresses.retain(|address| !pending.state.accounts.contains_key(address));
        drop(pending);

        let latest = self.latest_block.read();
        addresses.retain(|address| !latest.state.accounts.contains_key(address));
    }

    /// Retains only the slot keys that are missing from both the pending and latest temporary states.
    ///
    /// Batched: each lock is acquired once for the whole key set, instead of once per key,
    /// to reduce contention with the executor.
    pub fn retain_missing_slots(&self, slot_keys: &mut Vec<(Address, SlotIndex)>) {
        let pending = self.pending_block.read();
        slot_keys.retain(|slot_key| !pending.state.slots.contains_key(slot_key));
        drop(pending);

        let latest = self.latest_block.read();
        slot_keys.retain(|slot_key| !latest.state.slots.contains_key(slot_key));
    }

    // -------------------------------------------------------------------------
    // Direct state manipulation (for testing)
    // -------------------------------------------------------------------------

    #[cfg(feature = "dev")]
    pub fn save_slot(&self, address: Address, slot: Slot) -> anyhow::Result<(), StorageError> {
        let mut pending_block = self.pending_block.write();
        pending_block.state.slots.insert((address, slot.index), CompleteValue::Changed(slot.value));
        Ok(())
    }

    #[cfg(feature = "dev")]
    pub fn save_account_nonce(&self, address: Address, nonce: Nonce) -> anyhow::Result<(), StorageError> {
        let mut pending_block = self.pending_block.write();

        // Only update if the account exists
        if let Some(account) = pending_block.state.accounts.get_mut(&address) {
            account.nonce.apply(nonce);
        }

        Ok(())
    }

    #[cfg(feature = "dev")]
    pub fn save_account_balance(&self, address: Address, balance: Wei) -> anyhow::Result<(), StorageError> {
        let mut pending_block = self.pending_block.write();

        // Only update if the account exists
        if let Some(account) = pending_block.state.accounts.get_mut(&address) {
            account.balance.apply(balance);
        }

        Ok(())
    }

    #[cfg(feature = "dev")]
    pub fn save_account_code(&self, address: Address, code: Bytes) -> anyhow::Result<(), StorageError> {
        use crate::alias::RevmBytecode;

        let mut pending_block = self.pending_block.write();

        // Only update if the account exists
        if let Some(account) = pending_block.state.accounts.get_mut(&address) {
            account.bytecode.apply(if code.0.is_empty() {
                None
            } else {
                Some(RevmBytecode::new_raw(code.0.into()))
            });
        }

        Ok(())
    }

    // -------------------------------------------------------------------------
    // Global state
    // -------------------------------------------------------------------------
    #[cfg(feature = "dev")]
    pub fn reset(&self, parent_block: Block) {
        let _journal_creation_lock = self.journal_creation_lock.write();
        let mut pending = self.pending_block.write();
        pending.reset(parent_block.hash());
        pending.journal = self
            .with_journal
            .load(Ordering::Relaxed)
            .then(|| InMemoryTemporaryStorageState::create_journal(pending.block.header))
            .flatten();

        *self.latest_block.write() = InMemoryTemporaryStorageState::<Arc<Block>>::new(parent_block, State::default(), None);
    }
}

// -----------------------------------------------------------------------------
// Inner State
// -----------------------------------------------------------------------------

#[derive(Debug)]
struct InMemoryTemporaryStorageState<T> {
    block: T,
    state: State<Complete>,
    journal: Option<RollingJournal>,
}

impl InMemoryTemporaryStorageState<PendingBlock> {
    pub fn into_latest_state(self, hash: Hash, tx_root: Hash) -> InMemoryTemporaryStorageState<Arc<Block>> {
        let block = self.block.into_block(hash, tx_root);
        InMemoryTemporaryStorageState::<Arc<Block>>::new(block, self.state, self.journal)
    }
}

impl InMemoryTemporaryStorageState<Arc<Block>> {
    pub fn new(block: Block, state: State<Complete>, journal: Option<RollingJournal>) -> Self {
        Self {
            block: Arc::new(block),
            state,
            journal,
        }
    }
}

impl InMemoryTemporaryStorageState<PendingBlock> {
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

    #[cfg(feature = "dev")]
    pub fn reset(&mut self, parent_hash: Hash) {
        self.block = PendingBlock::new_at_now(BlockNumber::ONE, parent_hash);
        self.state = State::default();
    }
}
