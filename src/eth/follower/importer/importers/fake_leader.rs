use std::sync::Arc;

use anyhow::bail;
use stratus_metrics::timed;

use crate::GlobalState;
use crate::eth::executor::Executor;
use crate::eth::executor::ExecutorError;
use crate::eth::follower::importer::fetchers::DataFetcher;
use crate::eth::follower::importer::fetchers::fake_leader::FakeLeaderFetcher;
use crate::eth::follower::importer::importers::ImportData;
use crate::eth::follower::importer::importers::ImporterWorker;
use crate::eth::follower::importer::importers::block_hash_matches;
use crate::eth::follower::importer::importers::reexecute_imported_transactions;
use crate::eth::miner::Miner;
use crate::eth::miner::miner::interval_miner::commit_retry;
use crate::eth::storage::StratusStorage;
use crate::eth::types::Block;
use crate::eth::types::StratusError;

pub struct FakeLeaderWorker {
    pub executor: Arc<Executor>,
    pub miner: Arc<Miner>,
    pub storage: Arc<StratusStorage>,
}

impl ImportData for <FakeLeaderWorker as ImporterWorker>::DataType {
    fn block_number(&self) -> crate::eth::types::BlockNumber {
        self.0.number()
    }
}

impl ImporterWorker for FakeLeaderWorker {
    type DataType = <FakeLeaderFetcher as DataFetcher>::PostProcessType;

    #[timed(import_online_mined_block)]
    async fn import(&self, (fetched, (expected_block, expected_changes)): Self::DataType) -> anyhow::Result<usize> {
        let block = fetched;

        let block_tx_len = block.transactions.len();

        for result in reexecute_imported_transactions(self.storage.as_ref(), self.executor.as_ref(), &block) {
            if let Err(e) = result {
                match e {
                    StratusError::Executor(ExecutorError::Nonce { transaction: _, account: _ }) => {
                        tracing::warn!(reason = ?e, "transaction failed, was this node restarted?");
                    }
                    _ => {
                        tracing::error!(reason = ?e, "transaction failed");
                        GlobalState::shutdown_from("Importer (FakeMiner)", "Transaction Failed");
                        bail!(e);
                    }
                }
            }
        }

        let miner_guard = self.miner.locks.mine_and_commit.lock();
        let (mined_block, changes) = self.miner.mine_local();

        let final_expected_changes = expected_changes.complete(self.storage.as_ref())?.finalize();
        let final_changes = changes.clone().finalize();
        if final_changes != final_expected_changes {
            tracing::error!(?mined_block, "execution changes result mismatch between leader and fake leader");
            bail!("execution changes mismatch between leader and fake leader")
        }

        if !blocks_match(&mined_block, &expected_block) {
            tracing::error!(?mined_block, ?expected_block, "block mismatch between leader and fake leader");
            bail!("block mismatch between leader and fake leader")
        }

        commit_retry(&self.miner, mined_block, changes, miner_guard);
        Ok(block_tx_len)
    }
}

fn blocks_match(mined_block: &Block, imported_block: &Block) -> bool {
    if mined_block == imported_block {
        return true;
    }
    if !block_hash_matches(mined_block, imported_block) {
        return false;
    }

    let legacy_parent_hash = imported_block.number().prev().map(|number| number.hash()).unwrap_or_default();
    if imported_block.header.parent_hash != legacy_parent_hash || imported_block.transactions.iter().any(|tx| tx.mined_data.block_hash != imported_block.hash())
    {
        return false;
    }

    let mut imported_block = imported_block.clone();
    imported_block.header.hash = mined_block.hash();
    imported_block.header.parent_hash = mined_block.header.parent_hash;
    for tx in &mut imported_block.transactions {
        tx.mined_data.block_hash = mined_block.hash();
    }
    mined_block == &imported_block
}
