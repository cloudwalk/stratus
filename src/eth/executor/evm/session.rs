use std::sync::Arc;
use std::time::Instant;

use alloy_primitives::Uint;
use anyhow::anyhow;
use revm::Database;
use revm::DatabaseRef;
use revm::primitives::B256;
use revm::primitives::U256;
use revm::state::AccountInfo;

use crate::alias::RevmAddress;
use crate::alias::RevmBytecode;
use crate::eth::executor::State;
use crate::eth::executor::evm::types::StorageMetrics;
use crate::eth::executor::types::state::Complete;
use crate::eth::storage::FoundAt;
use crate::eth::storage::StorageError;
use crate::eth::storage::StratusStorage;
use crate::eth::types::Account;
use crate::eth::types::Address;
use crate::eth::types::BlockNumber;
use crate::eth::types::SlotIndex;
use crate::eth::types::SlotValue;
use crate::eth::types::StratusError;
use crate::eth::types::TargetState;

/// Contextual data that is read or set durint the execution of a transaction in the EVM.
pub struct RevmSession {
    /// Service to communicate with the storage.
    pub storage: Arc<StratusStorage>,

    /// Input passed to EVM to execute the transaction.
    pub target_state: TargetState,

    /// Metrics collected during EVM execution.
    pub metrics: StorageMetrics,

    /// State of the last two blocks, kept between transactions. Present in the session of the transaction executor.
    kept: Option<KeptState>,
}

impl RevmSession {
    /// Creates the base session to be used with REVM.
    pub fn new(storage: Arc<StratusStorage>) -> Self {
        Self {
            storage,
            target_state: TargetState::default(),
            metrics: StorageMetrics::default(),
            kept: None,
        }
    }

    /// Creates the session of the transaction executor, which keeps the state of the transactions it saves.
    pub fn new_keeping_state(storage: Arc<StratusStorage>) -> Self {
        let kept = KeptState::start(&storage);
        Self {
            kept: Some(kept),
            ..Self::new(storage)
        }
    }

    /// Resets the session to be used with a new transaction.
    pub fn reset(&mut self, target_state: TargetState) {
        self.target_state = target_state;
        self.metrics = StorageMetrics::default();
    }

    /// Prepares the kept state for a transaction that executes in the pending block `number`.
    pub fn begin_transaction(&mut self, number: BlockNumber) {
        if let Some(kept) = &mut self.kept {
            kept.begin_transaction(number);
        }
    }

    /// Keeps the state of a transaction saved to the pending block.
    pub fn keep_saved_state(&mut self, state: State<Complete>) {
        if let Some(kept) = &mut self.kept {
            kept.current.merge(state);
        }
    }
}

/// State of the transactions this executor saved to the pending block and to the block before it.
///
/// Those are the two blocks whose state the temporary storage holds, so a transaction reads them here and the state of
/// older blocks from the permanent storage.
struct KeptState {
    /// Pending block of the last transaction.
    block: BlockNumber,

    /// State of the transactions saved to `block`.
    current: State<Complete>,

    /// State of the transactions saved to the block before `block`, which the permanent storage may still be saving.
    previous: State<Complete>,
}

impl KeptState {
    /// Starts from the state the temporary storage holds.
    fn start(storage: &StratusStorage) -> Self {
        let (block, current, previous) = storage.read_pending_and_latest_state();
        Self { block, current, previous }
    }

    /// Moves to the pending block `number`.
    ///
    /// Blocks between `block` and `number` were empty or replicated from another node. Either way the state kept from
    /// before them is in the permanent storage, where a replicated block may have changed it, so it is dropped.
    fn begin_transaction(&mut self, target_block: BlockNumber) {
        if target_block == self.block {
            return;
        }

        let current_state = std::mem::take(&mut self.current);
        self.previous = if target_block.prev() == Some(self.block) {
            current_state
        } else {
            State::default()
        };
        self.block = target_block;
    }

    fn account(&self, address: Address) -> Option<Account> {
        let account = self.current.accounts.get(&address).or_else(|| self.previous.accounts.get(&address))?;
        Some(account.clone().to_account(address))
    }

    fn slot(&self, address: Address, index: SlotIndex) -> Option<SlotValue> {
        let key = (address, index);
        let value = self.current.slots.get(&key).or_else(|| self.previous.slots.get(&key))?;
        Some(*value.value())
    }
}

impl Database for RevmSession {
    type Error = StratusError;

    fn basic(&mut self, revm_address: RevmAddress) -> Result<Option<AccountInfo>, StratusError> {
        let start = Instant::now();
        let (account, found_at) = self.read_account(revm_address)?;
        self.metrics.account_reads.record(found_at, start.elapsed());
        Ok(account)
    }

    fn storage(&mut self, revm_address: RevmAddress, revm_index: U256) -> Result<U256, StratusError> {
        let start = Instant::now();
        let (slot, found_at) = self.read_slot(revm_address, revm_index)?;
        self.metrics.slot_reads.record(found_at, start.elapsed());
        Ok(slot)
    }

    fn code_by_hash(&mut self, _: B256) -> Result<RevmBytecode, StratusError> {
        Err(anyhow!("code by hash opcode not implemented").into())
    }

    fn block_hash(&mut self, block_number: u64) -> Result<B256, StratusError> {
        // The parent of the pending block may still be on its way to the permanent storage.
        if let Some(kept) = &self.kept
            && kept.block.prev() == Some(block_number.into())
            && let Some(parent_hash) = self.storage.read_pending_parent_hash(kept.block)
        {
            return Ok(parent_hash.into());
        }

        match self.storage.read_block(crate::eth::rpc::BlockFilter::Number(block_number.into())) {
            Ok(Some(block)) => Ok(block.hash().into()),
            Ok(None) => Ok(B256::ZERO),
            Err(err) => Err(err.into()),
        }
    }
}

impl DatabaseRef for RevmSession {
    type Error = StratusError;

    fn basic_ref(&self, address: revm::primitives::Address) -> Result<Option<AccountInfo>, Self::Error> {
        Ok(self.read_account(address)?.0)
    }

    fn storage_ref(&self, address: revm::primitives::Address, index: U256) -> Result<U256, Self::Error> {
        Ok(self.read_slot(address, index)?.0)
    }

    fn block_hash_ref(&self, _: u64) -> Result<B256, Self::Error> {
        Err(anyhow!("block hash opcode not implemented").into())
    }

    fn code_by_hash_ref(&self, _code_hash: B256) -> Result<revm::state::Bytecode, Self::Error> {
        Err(anyhow!("code by hash opcode not implemented").into())
    }
}

impl RevmSession {
    pub fn read_account(&self, address: revm::primitives::Address) -> Result<(Option<AccountInfo>, FoundAt), StorageError> {
        let address: Address = address.into();

        if address.is_ignored() {
            return Ok((None, FoundAt::Temp));
        }

        if let Some(account) = self.kept.as_ref().and_then(|kept| kept.account(address)) {
            return Ok((Some(account.into()), FoundAt::Temp));
        }

        let (account, found_at) = self.storage.read_account(address, self.storage_target())?;
        Ok((Some(account.into()), found_at))
    }

    pub fn read_slot(&self, address: revm::primitives::Address, index: U256) -> Result<(U256, FoundAt), StorageError> {
        let address: Address = address.into();

        if address.is_ignored() {
            return Ok((Uint::default(), FoundAt::Temp));
        }

        let index: SlotIndex = index.into();

        if let Some(value) = self.kept.as_ref().and_then(|kept| kept.slot(address, index)) {
            return Ok((value.into(), FoundAt::Temp));
        }

        // load slot from storage
        let (slot, found_at) = self.storage.read_slot(address, index, self.storage_target())?;

        Ok((slot.value.into(), found_at))
    }

    /// Target of the reads that reach the storage. The kept state covers what the temporary storage holds, so a
    /// session that has it reads the mined state.
    fn storage_target(&self) -> TargetState {
        match self.kept {
            Some(_) => TargetState::Latest,
            None => self.target_state,
        }
    }
}
