use alloy_primitives::B256;
use alloy_primitives::Keccak256;
use alloy_trie::root::ordered_trie_root;
use display_json::DebugAsJson;
use indexmap::IndexMap;

use crate::eth::executor::TransactionExecution;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
use crate::eth::types::Hash;

/// Block that is being mined and receiving updates.
#[derive(DebugAsJson, Clone, Default, serde::Serialize)]
pub struct PendingBlock {
    pub header: BlockInfo,
    pub parent_hash: Hash,
    pub transactions: IndexMap<Hash, TransactionExecution>,
}

impl PendingBlock {
    /// Creates a new [`PendingBlock`] with the specified number.
    pub fn new_at_now(number: BlockNumber, parent_hash: Hash) -> Self {
        Self {
            header: BlockInfo::new_at_now(number),
            parent_hash,
            transactions: IndexMap::new(),
        }
    }

    /// Adds a transaction execution to the block.
    pub fn push_transaction(&mut self, tx: TransactionExecution) {
        self.transactions.insert(tx.info.hash, tx);
    }

    pub fn tx_root(&self) -> Hash {
        let txs_hashes = self.transactions.values().map(|tx| B256::from(tx.info.hash)).collect::<Vec<_>>();
        ordered_trie_root(&txs_hashes).into()
    }

    pub fn compute_hash(&self, tx_root: Hash) -> Hash {
        let mut hasher = Keccak256::new();

        hasher.update(self.header.number.as_u64().to_be_bytes());
        hasher.update(self.header.timestamp.to_be_bytes());
        hasher.update(tx_root);
        hasher.update(self.parent_hash.as_ref());
        hasher.finalize().into()
    }
}
