//! In-memory temporary storage.

use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;

use parking_lot::RwLock;
use parking_lot::RwLockUpgradableReadGuard;
#[cfg(not(feature = "dev"))]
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
use crate::eth::types::TransactionInput;
use crate::eth::types::TransactionMined;
use crate::eth::types::TransactionStage;
use crate::eth::types::UnixTime;
#[cfg(feature = "dev")]
use crate::eth::types::UnixTimeNow;
#[cfg(feature = "dev")]
use crate::eth::types::Wei;

#[derive(Debug)]
pub struct InMemoryTemporaryStorage {
    pending_block: RwLock<InMemoryTemporaryStorageState>,
    latest_block: RwLock<Option<(InMemoryTemporaryStorageState, Hash)>>,
    /// Whether new pending blocks open a journal
    with_journal: AtomicBool,
}

impl InMemoryTemporaryStorage {
    pub fn new(block_number: BlockNumber, parent_hash: Hash) -> Self {
        Self {
            pending_block: RwLock::new(InMemoryTemporaryStorageState::new(block_number, parent_hash, false)),
            latest_block: RwLock::new(None),
            with_journal: AtomicBool::new(false),
        }
    }

    /// Creates the temporary storage at the pending block number derived from the permanent
    /// storage.
    pub fn from_perm_storage(perm_storage: &RocksPermanentStorage) -> anyhow::Result<Self> {
        tracing::info!("creating temporary storage");
        let latest_block_hash = perm_storage
            .read_block(crate::eth::rpc::BlockFilter::Latest)?
            .map(|block| block.hash())
            .unwrap_or_default();

        let mined_block_number = perm_storage.read_mined_block_number();
        let pending_block_number = if perm_storage.has_genesis()? && mined_block_number != BlockNumber::ZERO {
            mined_block_number + 1
        } else {
            BlockNumber::ZERO
        };

        Ok(Self::new(pending_block_number, latest_block_hash))
    }

    // -------------------------------------------------------------------------
    // Block number
    // -------------------------------------------------------------------------

    pub fn read_pending_block_header(&self) -> BlockInfo {
        let pending_block = self.pending_block.read();
        pending_block.block.header
    }

    pub fn set_pending_header(&self, number: BlockNumber, timestamp: UnixTime) {
        let mut pending_block = self.pending_block.write();
        pending_block.block.header.number = number;
        pending_block.block.header.timestamp = timestamp.into();
    }

    // -------------------------------------------------------------------------
    // Block and executions
    // -------------------------------------------------------------------------

    pub fn save_pending_execution(&self, tx: TransactionExecution, state: State<Complete>, journal_record: Option<&JournalRecord>) -> Result<(), StorageError> {
        let pending_block = self.pending_block.upgradable_read();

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

        let mut pending_block = RwLockUpgradableReadGuard::<InMemoryTemporaryStorageState>::upgrade(pending_block);

        if let (Some(journal), Some(record)) = (pending_block.journal.as_mut(), journal_record) {
            let _ = journal.append(record).inspect_err(|err| tracing::error!(?err, "append to journal failed"));
        }
        pending_block.state.merge(state);
        pending_block.block.push_transaction(tx);

        Ok(())
    }

    pub fn read_pending_executions(&self) -> Vec<TransactionExecution> {
        self.pending_block.read().block.transactions.iter().map(|(_, tx)| tx.clone()).collect()
    }

    /// Starts journaling the pending block and every block after it
    pub fn start_journal(&self) {
        let mut pending_block = self.pending_block.write();
        self.with_journal.store(true, Ordering::Relaxed);
        pending_block.journal = InMemoryTemporaryStorageState::create_journal(pending_block.block.header);
    }

    pub fn finish_pending_block(&self, hash_override: Option<Hash>) -> (PendingBlock, State<Complete>) {
        let pending_block = self.pending_block.upgradable_read();

        // This has to happen BEFORE creating the new state, because UnixTimeNow::default() may change the offset.
        #[cfg(feature = "dev")]
        let (finished_block, state, block_hash) = {
            let mut finished_block = pending_block.block.clone();
            // Update block timestamp only if evm_setNextBlockTimestamp was called,
            // otherwise keep the original timestamp from pending block creation
            if UnixTime::evm_set_next_block_timestamp_was_called() {
                finished_block.header.timestamp = UnixTimeNow::default();
            }
            let block_hash = finished_block.compute_hash();
            (finished_block, pending_block.state.clone(), block_hash)
        };
        #[cfg(not(feature = "dev"))]
        let block_hash = hash_override.unwrap_or_else(|| pending_block.block.compute_hash());

        let next_state = InMemoryTemporaryStorageState::new(
            pending_block.block.header.number.next_block_number(),
            block_hash,
            self.with_journal.load(Ordering::Relaxed),
        );

        let mut pending_block = RwLockUpgradableReadGuard::<InMemoryTemporaryStorageState>::upgrade(pending_block);
        let mut latest = self.latest_block.write();

        let retired = latest.replace((std::mem::replace(&mut *pending_block, next_state), block_hash));

        drop(pending_block);

        #[cfg(not(feature = "dev"))]
        let (finished_block, state) = {
            let latest = RwLockWriteGuard::<Option<(InMemoryTemporaryStorageState, Hash)>>::downgrade(latest);

            #[allow(clippy::expect_used)]
            let (latest_state, _) = latest.as_ref().expect("latest should be Some after finishing the pending block");
            (latest_state.block.clone(), latest_state.state.clone())
        };
        #[cfg(feature = "dev")]
        drop(latest);

        // dropping the retired state removes its journal file and unmaps it, so it happens after the locks are released
        drop(retired);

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
        let (block, block_hash) = latest.as_ref()?;
        let (index, _, execution) = block.block.transactions.get_full(&hash)?;
        let first_log_index: u64 = block.block.transactions.values().take(index).map(|tx| tx.logs().len() as u64).sum();
        Some(TransactionStage::Mined(TransactionMined::from_execution(
            execution.clone(),
            *block_hash,
            (index as u64).into(),
            first_log_index.into(),
        )))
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
                .as_ref()
                .and_then(|latest| latest.0.state.accounts.get(&address))
                .map(|account| account.clone().to_account(address)),
        }
    }

    pub fn read_slot(&self, address: Address, index: SlotIndex) -> Option<Slot> {
        match self.pending_block.read().state.slots.get(&(address, index)) {
            Some(pending_value) => Some(Slot::new(index, *pending_value.value())),
            None => self
                .latest_block
                .read()
                .as_ref()
                .and_then(|latest| latest.0.state.slots.get(&(address, index)).map(|value| Slot::new(index, *value.value()))),
        }
    }

    /// Retains only the addresses that are missing from both the pending and latest temporary states.
    ///
    /// Batched: each lock is acquired once for the whole key set, instead of once per key,
    /// to reduce contention with the executor.
    pub fn retain_missing_accounts(&self, addresses: &mut Vec<Address>) {
        {
            let pending_block = self.pending_block.read();
            addresses.retain(|address| !pending_block.state.accounts.contains_key(address));
        }
        let latest_block = self.latest_block.read();
        if let Some(latest_block) = latest_block.as_ref() {
            addresses.retain(|address| !latest_block.0.state.accounts.contains_key(address));
        }
    }

    /// Retains only the slot keys that are missing from both the pending and latest temporary states.
    ///
    /// Batched: each lock is acquired once for the whole key set, instead of once per key,
    /// to reduce contention with the executor.
    pub fn retain_missing_slots(&self, slot_keys: &mut Vec<(Address, SlotIndex)>) {
        {
            let pending_block = self.pending_block.read();
            slot_keys.retain(|slot_key| !pending_block.state.slots.contains_key(slot_key));
        }
        let latest_block = self.latest_block.read();
        if let Some(latest_block) = latest_block.as_ref() {
            slot_keys.retain(|slot_key| !latest_block.0.state.slots.contains_key(slot_key));
        }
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
    pub fn reset(&self, parent_hash: Hash) {
        let mut pending = self.pending_block.write();
        pending.reset(parent_hash);
        pending.journal = self
            .with_journal
            .load(Ordering::Relaxed)
            .then(|| InMemoryTemporaryStorageState::create_journal(pending.block.header))
            .flatten();
        *self.latest_block.write() = None;
    }
}

// -----------------------------------------------------------------------------
// Inner State
// -----------------------------------------------------------------------------

#[derive(Debug)]
struct InMemoryTemporaryStorageState {
    /// Block that is being mined.
    block: PendingBlock,

    /// Last state of accounts and slots. Can be recreated from the executions inside the pending block.
    state: State<Complete>,

    journal: Option<RollingJournal>,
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

    #[cfg(feature = "dev")]
    pub fn reset(&mut self, parent_hash: Hash) {
        self.block = PendingBlock::new_at_now(BlockNumber::ONE, parent_hash);
        self.state = State::default();
    }
}
