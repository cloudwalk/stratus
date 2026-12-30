//! Transaction execution against the state of the pending and latest blocks, in-process over a
//! node built from its storage, miner and executor.

use std::ffi::OsString;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use indexmap::IndexMap;
use stratus::config::StratusConfig;
use stratus::eth::executor::Executor;
use stratus::eth::executor::State;
use stratus::eth::executor::types::state::AccountChanges;
use stratus::eth::executor::types::state::CompleteValue;
use stratus::eth::miner::Miner;
use stratus::eth::miner::MinerMode;
use stratus::eth::miner::miner::CommitItem;
use stratus::eth::storage::InMemoryTemporaryStorage;
use stratus::eth::storage::RocksPermanentStorage;
use stratus::eth::storage::StratusStorage;
use stratus::eth::types::Account;
use stratus::eth::types::Address;
use stratus::eth::types::Block;
use stratus::eth::types::BlockHeader;
use stratus::eth::types::Bytes;
use stratus::eth::types::Hash;
use stratus::eth::types::Nonce;
use stratus::eth::types::Signer;
use stratus::eth::types::SlotIndex;
use stratus::eth::types::SlotValue;
use stratus::eth::types::StratusError;
use stratus::eth::types::TargetState;
use stratus::eth::types::TransactionInput;
use stratus::eth::types::Wei;
use tempfile::TempDir;

const SENDER: Address = Address::new([0xa1; 20]);
const RECEIVER: Address = Address::new([0xb2; 20]);

struct Node {
    storage: Arc<StratusStorage>,
    miner: Arc<Miner>,
    executor: Executor,
    config: StratusConfig,
    /// Holds the RocksDB files of the node.
    _data: TempDir,
}

impl Node {
    /// Starts a node over a fresh storage where `SENDER` is funded by a mined block.
    fn start() -> Self {
        // the transaction gas limit bounds how long a transaction that loops until it runs out of gas executes
        let args = [
            "--leader",
            "--block-mode=external",
            "--executor-chain-id=2008",
            "--executor-transaction-max-gas-limit=10000000",
            "--rocks-file-descriptors-limit=1024",
        ];
        let argv: Vec<OsString> = args.iter().map(OsString::from).collect();
        let config = StratusConfig::load_from(&argv, "").expect("config");

        let data = TempDir::new().expect("data directory");
        let perm_config = &config.storage.perm_storage;
        let perm = RocksPermanentStorage::new(
            data.path().join("rocksdb").to_string_lossy().into_owned(),
            perm_config.rocks_shutdown_timeout,
            perm_config.rocks_cf_cache.clone(),
            true,
            None,
            perm_config.rocks_file_descriptors_limit,
        )
        .expect("permanent storage");
        let (genesis_block, genesis_state) = perm_config.genesis_block_and_state().expect("genesis");
        perm.save_block(&genesis_block, genesis_state.finalize()).expect("save genesis");
        let temp = InMemoryTemporaryStorage::from_perm_storage(&perm).expect("temporary storage");
        let storage = StratusStorage::new(
            temp,
            perm,
            config.storage.cache.init(),
            #[cfg(feature = "dev")]
            perm_config.clone(),
        );
        let storage = Arc::new(storage.expect("storage"));

        let miner = Arc::new(Miner::new(Arc::clone(&storage), MinerMode::External));
        let executor = Executor::new(Arc::clone(&storage), Arc::clone(&miner), config.executor);
        let node = Self {
            storage,
            miner,
            executor,
            config,
            _data: data,
        };
        node.replicate_block(0, 1_000_000);
        node
    }

    /// Replaces the executor with a new one, as the node does at startup.
    fn restart_executor(&mut self) {
        self.executor.shutdown();
        self.executor = Executor::new(Arc::clone(&self.storage), Arc::clone(&self.miner), self.config.executor);
    }

    /// Commits a block replicated from another node, where `SENDER` is at `nonce` with `balance`.
    fn replicate_block(&self, nonce: u64, balance: u64) {
        let header = self.storage.read_pending_block_header();
        let block = Block::new(
            BlockHeader::new(header.number, Hash::new([0xdd; 32]), Hash::ZERO, Hash::ZERO, *header.timestamp, 0.into()),
            IndexMap::new(),
        );
        let mut changes = State::default();
        changes.accounts.insert(
            SENDER,
            AccountChanges {
                nonce: CompleteValue::Changed(Nonce::from(nonce)),
                balance: CompleteValue::Changed(Wei::from(balance)),
                bytecode: CompleteValue::Original(None),
            },
        );
        self.miner
            .commit(CommitItem::ReplicationBlock(block), changes)
            .expect("commit replicated block");
    }

    /// Builds a transaction signed by `SENDER`.
    fn transaction(nonce: u64) -> TransactionInput {
        let mut tx = TransactionInput::default();
        let mut hash = [0xcc; 32];
        hash[..8].copy_from_slice(&nonce.to_be_bytes());
        tx.transaction_info.hash = Hash::new(hash);
        tx.execution_info.signer = Signer::Recovered(SENDER);
        tx.execution_info.nonce = Nonce::from(nonce);
        tx
    }

    /// Executes a transfer of `value` wei from `SENDER` to `RECEIVER`.
    fn transfer(&self, nonce: u64, value: u64) -> Result<(), StratusError> {
        let mut tx = Self::transaction(nonce);
        tx.execution_info.to = Some(RECEIVER);
        tx.execution_info.value = Wei::from(value);
        self.executor.execute_local_transaction(tx, None)
    }

    /// Deploys, as `SENDER`, a contract with the given init code and returns its address.
    fn deploy(&self, nonce: u64, init_code: &[u8]) -> Address {
        let mut tx = Self::transaction(nonce);
        tx.execution_info.input = Bytes::from(init_code);
        self.executor.execute_local_transaction(tx, None).expect("deployment");
        let deployment = self.storage.pending_transactions().pop().expect("pending deployment");
        deployment.output.deployed_contract_address.expect("deployed contract address")
    }

    fn mine(&self) {
        self.miner.mine_local_and_commit().expect("mine and commit");
    }

    fn pending_account(&self, address: Address) -> Account {
        self.storage.read_account(address, TargetState::Pending).expect("read account").0
    }

    fn pending_balance(&self, address: Address) -> Wei {
        self.pending_account(address).balance
    }

    fn pending_slot(&self, address: Address, index: SlotIndex) -> SlotValue {
        self.storage.read_slot(address, index, TargetState::Pending).expect("read slot").0.value
    }
}

impl Drop for Node {
    /// Stops the executor and flushes RocksDB while the test is still running.
    ///
    /// The threads of the EVM pool hold the storage until the process exits. Left to them, the flush runs in whichever
    /// thread drops the storage last, while the process exit destroys the globals RocksDB reads, and it crashes.
    fn drop(&mut self) {
        self.executor.shutdown();
        self.storage.perm.state.shutdown();
    }
}

/// Transactions of one block and of the following blocks read the state left by the previous ones.
#[tokio::test]
async fn transactions_execute_against_the_state_of_the_previous_ones() {
    let node = Node::start();

    node.transfer(0, 100).expect("first transfer");
    node.transfer(1, 100).expect("second transfer of the same block");
    node.mine();
    node.transfer(2, 100).expect("transfer of the next block");
    node.mine();
    node.mine();
    node.mine();
    node.transfer(3, 100).expect("transfer after the kept entries were dropped");

    assert_eq!(node.pending_balance(RECEIVER), Wei::from(400u64));
    assert_eq!(node.pending_balance(SENDER), Wei::from(999_600u64));
}

/// A reused nonce fails against the kept state, and the failed attempt leaves that state untouched.
#[tokio::test]
async fn rejected_transaction_leaves_the_kept_state_untouched() {
    let node = Node::start();
    node.transfer(0, 100).expect("first transfer");

    node.transfer(0, 100).expect_err("nonce 0 was already used");
    node.transfer(1, 100).expect("the next nonce is still accepted");

    assert_eq!(node.pending_balance(RECEIVER), Wei::from(200u64));
}

/// A transaction whose block is mined while it executes is executed again in the next block, and its discarded
/// execution leaves nothing in the kept state.
#[tokio::test]
async fn execution_discarded_by_a_mined_block_is_left_out_of_the_kept_state() {
    // constructor: JUMPDEST PUSH1 0x00 JUMP, which loops until it runs out of gas
    const INFINITE_LOOP: [u8; 4] = [0x5b, 0x60, 0x00, 0x56];
    let node = Arc::new(Node::start());
    let first_block = node.storage.read_pending_block_header().number;

    let slow_transaction = thread::spawn({
        let node = Arc::clone(&node);
        move || {
            let mut deployment = Node::transaction(0);
            deployment.execution_info.input = Bytes::from(INFINITE_LOOP.as_slice());
            node.executor.execute_local_transaction(deployment, None)
        }
    });
    // lets the transaction start executing in the first block, then mines that block under it
    thread::sleep(Duration::from_millis(50));
    node.mine();
    slow_transaction
        .join()
        .expect("slow transaction thread")
        .expect("out of gas deployment is included");

    let pending = node.storage.pending_transactions();
    assert_eq!(pending.len(), 1);
    assert_eq!(
        pending[0].input.block_number,
        first_block.next_block_number(),
        "executed again in the next block"
    );

    // the nonce was used once: a kept discarded execution would have left the sender at nonce 2
    node.transfer(1, 100).expect("nonce that follows the deployment");
    assert_eq!(node.pending_account(SENDER).nonce, Nonce::from(2u64));
}

/// A transaction that follows blocks replicated from another node reads the state they wrote.
#[tokio::test]
async fn state_written_by_replicated_blocks_is_read() {
    let node = Node::start();
    node.transfer(0, 100).expect("transfer before the replicated blocks");
    node.mine();
    node.transfer(1, 100).expect("transfer before the replicated blocks");

    // the pending transfer goes into the first replicated block, then a second one follows
    node.replicate_block(4, 600);
    node.replicate_block(5, 500);

    node.transfer(2, 100).expect_err("nonce 2 is behind the replicated blocks");
    node.transfer(5, 100).expect("nonce set by the replicated blocks");

    assert_eq!(node.pending_balance(SENDER), Wei::from(400u64));
}

/// An executor that starts over a temporary storage holding transactions reads their state: the ones of the pending
/// block and the ones of a block that is still being committed.
#[tokio::test]
async fn state_held_by_the_temporary_storage_is_read_by_a_new_executor() {
    let mut node = Node::start();
    node.transfer(0, 100).expect("transfer of the block left uncommitted");
    let (block, changes) = node.miner.mine_local(None);
    node.transfer(1, 100).expect("transfer of the pending block");

    node.restart_executor();
    node.transfer(2, 100).expect("nonce and balances held by the temporary storage");
    node.miner.commit(CommitItem::Block(block), changes).expect("commit");
    node.mine();
    node.transfer(3, 100).expect("transfer of the block after the restart");

    assert_eq!(node.pending_balance(RECEIVER), Wei::from(400u64));
    assert_eq!(node.pending_balance(SENDER), Wei::from(999_600u64));
}

/// State saved to a block is still read one block later, while that block is being committed and the transactions
/// in between left it unused.
#[tokio::test]
async fn state_of_a_block_being_committed_is_read_during_the_next_block() {
    const OTHER_RECEIVER: Address = Address::new([0xc3; 20]);
    let node = Node::start();
    node.transfer(0, 100).expect("transfer that changes the receiver");

    // the block is in the temporary storage only
    let (block, changes) = node.miner.mine_local(None);

    let mut unrelated = Node::transaction(1);
    unrelated.execution_info.to = Some(OTHER_RECEIVER);
    unrelated.execution_info.value = Wei::from(1u64);
    node.executor
        .execute_local_transaction(unrelated, None)
        .expect("transfer that leaves the receiver unused");
    node.transfer(2, 100)
        .expect("transfer that reads the receiver changed in the block being committed");
    node.miner.commit(CommitItem::Block(block), changes).expect("commit");

    assert_eq!(node.pending_balance(RECEIVER), Wei::from(200u64));
}

/// An account without code stays stored without bytecode after transactions use it.
#[tokio::test]
async fn account_without_code_is_stored_without_bytecode() {
    let node = Node::start();

    node.transfer(0, 100).expect("transfer");

    assert_eq!(node.pending_account(RECEIVER).bytecode, None);
    assert_eq!(node.pending_account(SENDER).bytecode, None);
}

/// `EXTCODEHASH` returns the hash of the contract code, for a contract of the pending block and for one read from
/// the permanent storage.
#[tokio::test]
async fn extcodehash_returns_the_hash_of_the_contract_code() {
    // constructor: returns the single byte 0x00 as the contract code
    const DEPLOY_CODE_00: [u8; 10] = [0x60, 0x00, 0x60, 0x00, 0x53, 0x60, 0x01, 0x60, 0x00, 0xf3];
    let node = Node::start();
    let target = node.deploy(0, &DEPLOY_CODE_00);

    // constructor: PUSH20 target, EXTCODEHASH, PUSH1 0, MSTORE, PUSH1 32, PUSH1 0, RETURN
    let mut return_target_code_hash = vec![0x73];
    return_target_code_hash.extend_from_slice(target.as_slice());
    return_target_code_hash.extend_from_slice(&[0x3f, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]);

    let read_in_the_same_block = node.deploy(1, &return_target_code_hash);
    node.mine();
    node.storage.clear_cache();
    let read_from_permanent_storage = node.deploy(2, &return_target_code_hash);

    for contract in [read_in_the_same_block, read_from_permanent_storage] {
        let code = node.pending_account(contract).bytecode.expect("contract code");
        assert_eq!(code.original_byte_slice(), alloy_primitives::keccak256([0u8]).as_slice());
    }
}

/// `BLOCKHASH` of the block before the pending one returns that block hash before and after it is committed.
#[tokio::test]
async fn blockhash_returns_the_hash_of_the_parent_block() {
    // constructor: PUSH1 1, NUMBER, SUB, BLOCKHASH, PUSH1 0, SSTORE, STOP
    // The hash goes to slot 0: returned as the contract code, a hash starting with 0xEF fails the deployment.
    const STORE_PARENT_HASH: [u8; 9] = [0x60, 0x01, 0x43, 0x03, 0x40, 0x60, 0x00, 0x55, 0x00];
    let node = Node::start();
    node.transfer(0, 1).expect("transfer");

    // the mined block is in the temporary storage only
    let (block, changes) = node.miner.mine_local(None);
    let uncommitted_parent = node.deploy(1, &STORE_PARENT_HASH);
    node.miner.commit(CommitItem::Block(Arc::clone(&block)), changes).expect("commit");
    let committed_parent = node.deploy(2, &STORE_PARENT_HASH);

    for contract in [uncommitted_parent, committed_parent] {
        assert_eq!(node.pending_slot(contract, SlotIndex::ZERO), SlotValue::from(block.hash().0));
    }
}
