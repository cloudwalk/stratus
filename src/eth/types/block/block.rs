use alloy_primitives::B256;
use alloy_rpc_types_eth::BlockTransactions;
use display_json::DebugAsJson;
use indexmap::IndexMap;
use itertools::Itertools;

use crate::alias::AlloyBlockAlloyTransaction;
use crate::alias::AlloyBlockB256;
use crate::alias::AlloyTransaction;
use crate::alias::JsonValue;
use crate::eth::executor::TransactionExecution;
use crate::eth::types::BlockHeader;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
use crate::eth::types::Hash;
use crate::eth::types::Index;
use crate::eth::types::LogMessage;
use crate::eth::types::PendingBlock;
use crate::eth::types::TransactionMined;
use crate::eth::types::UnixTime;
use crate::ext::to_json_value;

#[derive(DebugAsJson, Clone, PartialEq, Eq, serde::Serialize)]
#[cfg_attr(test, derive(fake::Dummy))]
pub struct Block {
    pub header: BlockHeader,
    pub transactions: Vec<TransactionMined>,
}

impl Block {
    /// Creates a new block with the given number and timestamp.
    pub fn new(header: BlockHeader, transactions: Vec<TransactionMined>) -> Self {
        Self { header, transactions }
    }

    /// Constructs an empty genesis block.
    pub fn genesis() -> Block {
        PendingBlock {
            header: BlockInfo {
                number: BlockNumber::ZERO,
                timestamp: UnixTime::from(1702568764).into(),
            },
            parent_hash: Hash::ZERO,
            transactions: IndexMap::new(),
        }
        .into()
    }

    /// Serializes itself to JSON-RPC block format with full transactions included.
    pub fn to_json_rpc_with_full_transactions(self) -> JsonValue {
        let alloy_block: AlloyBlockAlloyTransaction = self.into();
        to_json_value(alloy_block)
    }

    /// Serializes itself to JSON-RPC block format with only transactions hashes included.
    pub fn to_json_rpc_with_transactions_hashes(self) -> JsonValue {
        let alloy_block: AlloyBlockB256 = self.into();
        to_json_value(alloy_block)
    }

    /// Returns the block number.
    pub fn number(&self) -> BlockNumber {
        self.header.number
    }

    /// Returns the block hash.
    pub fn hash(&self) -> Hash {
        self.header.hash
    }

    pub fn timestamp(&self) -> UnixTime {
        self.header.timestamp
    }

    pub fn create_log_messages(&self) -> Vec<LogMessage> {
        let mut log_messages = vec![];
        for (transaction_index, tx) in self.transactions.iter().enumerate() {
            for (idx, log) in tx.logs().iter().enumerate() {
                log_messages.push(LogMessage {
                    log: log.clone(),
                    transaction_hash: tx.info.hash,
                    transaction_index: (transaction_index as u64).into(),
                    block_hash: self.hash(),
                    block_number: self.number(),
                    index: tx.mined_data.first_log_index + Index(idx as u64),
                });
            }
        }
        log_messages
    }
}

impl From<PendingBlock> for Block {
    fn from(value: PendingBlock) -> Self {
        let mut block_header = BlockHeader::new(
            value.header.number,
            value.compute_hash(),
            value.parent_hash,
            value.tx_root(),
            *value.header.timestamp,
            (value.transactions.len() as u64).into(),
        );

        let txs: Vec<TransactionExecution> = value.transactions.into_values().collect();
        let mut transactions = Vec::with_capacity(txs.len());

        let mut log_index = Index::ZERO;
        for (tx_idx, execution) in txs.into_iter().enumerate() {
            let log_count = execution.output.logs.len() as u64;
            let transaction_mined = TransactionMined::from_execution(execution, block_header.hash, (tx_idx as u64).into(), log_index);
            block_header.gas_used += transaction_mined.execution.output.gas_used;
            for log in transaction_mined.logs() {
                block_header.bloom.accrue_log(log);
            }
            transactions.push(transaction_mined);
            log_index += Index(log_count);
        }

        Block::new(block_header, transactions)
    }
}

// -----------------------------------------------------------------------------
// Conversions: Self -> Other
// -----------------------------------------------------------------------------
impl From<Block> for AlloyBlockAlloyTransaction {
    fn from(block: Block) -> Self {
        let alloy_block: AlloyBlockAlloyTransaction = block.header.into();
        let transactions: Vec<AlloyTransaction> = block.transactions.into_iter().map_into().collect();

        Self {
            transactions: BlockTransactions::Full(transactions),
            ..alloy_block
        }
    }
}

impl From<Block> for AlloyBlockB256 {
    fn from(block: Block) -> Self {
        let alloy_block: AlloyBlockB256 = block.header.into();
        let transaction_hashes: Vec<B256> = block.transactions.into_iter().map(|x| x.info.hash).map(B256::from).collect();

        Self {
            transactions: BlockTransactions::Hashes(transaction_hashes),
            ..alloy_block
        }
    }
}
