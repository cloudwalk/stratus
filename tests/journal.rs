use std::fs;
use std::time::Duration;

use stratus::eth::executor::ExecutionResult;
use stratus::eth::executor::State;
use stratus::eth::executor::TransactionExecution;
use stratus::eth::executor::TransactionExecutionInput;
use stratus::eth::executor::TransactionExecutionResult;
use stratus::eth::executor::types::state::Complete;
use stratus::eth::storage::InMemoryTemporaryStorage;
use stratus::eth::storage::JournalRecord;
use stratus::eth::storage::PermanentStorageConfig;
use stratus::eth::storage::StorageError;
use stratus::eth::storage::TransactionJournal;
use stratus::eth::storage::permanent::RocksCfCacheConfig;
use stratus::eth::types::BlockInfo;
use stratus::eth::types::Signature;
use stratus::eth::types::TransactionInfo;
use stratus::eth::types::TransactionInput;
use stratus::eth::types::UnixTimeNow;

#[tokio::test]
async fn journal_public_lifecycle_and_pending_errors() {
    let directory = tempfile::tempdir().unwrap();
    let config = PermanentStorageConfig {
        database_path: directory.path().to_path_buf(),
        rocks_shutdown_timeout: Duration::from_secs(240),
        rocks_cf_cache: RocksCfCacheConfig::default(),
        rocks_disable_sync_write: false,
        rocks_cf_size_metrics_interval: None,
        rocks_file_descriptors_limit: 1024,
        genesis_path: None,
    };
    let perm = config.init().unwrap();

    let header = BlockInfo {
        number: 123.into(),
        timestamp: UnixTimeNow(456.into()),
    };
    let mut transaction = TransactionInput::default();
    transaction.execution_info.nonce = 7.into();
    let record = JournalRecord::encode(&transaction).unwrap();
    let journal_directory = directory.path().join("transaction-journal");

    let mut journal = TransactionJournal::create(header).unwrap();
    let entries = fs::read_dir(&journal_directory).unwrap().collect::<Vec<_>>();
    assert_eq!(entries.len(), 1);
    assert!(entries[0].as_ref().unwrap().path().extension().is_some_and(|extension| extension == "journal"));

    let mut sync_handle = journal.sync_handle().unwrap();
    journal.append(&record).unwrap();
    drop(journal);
    sync_handle.sync_all().unwrap();

    let mut journals = TransactionJournal::journaled_blocks().unwrap();
    let mut journal = journals.next().unwrap().unwrap();
    assert_eq!(journal.number(), header.number);
    let block = journal.block().unwrap();
    assert_eq!(block.header.number, header.number);
    assert_eq!(block.header.timestamp, header.timestamp);
    assert_eq!(block.transactions, vec![transaction.clone()]);
    journal.retire().unwrap();
    assert!(journals.next().is_none());
    drop(journals);
    assert_eq!(fs::read_dir(&journal_directory).unwrap().count(), 0);

    let temp = InMemoryTemporaryStorage::from_perm_storage(&perm).unwrap();
    temp.start_journal().unwrap();
    let pending_header = temp.read_pending_block_header();
    let input = TransactionInput::default();
    let evm_input = TransactionExecutionInput::create(&input, pending_header);
    let result = TransactionExecutionResult {
        result: ExecutionResult::Success,
        ..Default::default()
    };
    let execution = TransactionExecution::new(TransactionInfo::default(), Signature::default(), evm_input, result);

    let err = temp.save_pending_execution(execution.clone(), State::<Complete>::default(), None).unwrap_err();
    assert!(matches!(err, StorageError::Journal { .. }));

    let pending_record = JournalRecord::encode(&input).unwrap();
    let mut pending_sync_handle = temp
        .save_pending_execution(execution, State::<Complete>::default(), Some(&pending_record))
        .unwrap();
    assert!(pending_sync_handle.is_some());
    pending_sync_handle.as_mut().unwrap().sync_all().unwrap();
    assert_eq!(temp.read_pending_executions().len(), 1);

    perm.shutdown().await;
}
