//! Sealing of a pending block into a mined block.

use stratus::eth::executor::TransactionExecution;
use stratus::eth::executor::TransactionExecutionInput;
use stratus::eth::executor::TransactionExecutionResult;
use stratus::eth::types::Address;
use stratus::eth::types::Hash;
use stratus::eth::types::Log;
use stratus::eth::types::LogTopic;
use stratus::eth::types::LogsBloom;
use stratus::eth::types::PendingBlock;
use stratus::eth::types::Signature;
use stratus::eth::types::TransactionInfo;

/// Builds a log emitted by an address and tagged with a topic that are both derived from `seed`.
fn log(seed: u8) -> Log {
    Log {
        address: Address::new([seed; 20]),
        topic0: Some(LogTopic::from([seed; 32])),
        ..Log::default()
    }
}

/// Builds an execution identified by `seed` that emitted `logs`.
fn execution(seed: u8, logs: Vec<Log>) -> TransactionExecution {
    let info = TransactionInfo {
        hash: Hash::new([seed; 32]),
        ..TransactionInfo::default()
    };
    let output = TransactionExecutionResult {
        logs,
        ..TransactionExecutionResult::default()
    };
    TransactionExecution::new(info, Signature::default(), TransactionExecutionInput::default(), output)
}

/// The header bloom of a sealed block covers the logs of every transaction.
#[test]
fn into_block_accrues_the_logs_of_every_transaction_into_the_header_bloom() {
    // three transactions with two logs each, every log different from the others
    let logs: Vec<Log> = (1..=6).map(log).collect();
    let mut pending = PendingBlock::default();
    let mut expected_bloom = LogsBloom::default();
    for (seed, logs) in (1..).zip(logs.chunks(2)) {
        for log in logs {
            expected_bloom.accrue_log(log);
        }
        let execution = execution(seed, logs.to_vec());
        pending.transactions.insert(execution.info.hash, execution);
    }

    let block = pending.into_block(Hash::ZERO, Hash::ZERO);

    assert_eq!(block.transactions.len(), 3);
    assert_eq!(block.header.bloom, expected_bloom);
    // the bloom of the first transaction alone is a different one
    let mut first_transaction_bloom = LogsBloom::default();
    for log in &logs[..2] {
        first_transaction_bloom.accrue_log(log);
    }
    assert_ne!(expected_bloom, first_transaction_bloom);
}
