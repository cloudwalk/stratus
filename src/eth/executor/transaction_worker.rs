use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;
use std::thread::JoinHandle;
use std::time::Duration;

use parking_lot::Mutex;
use stratus_metrics::timed;
use tracing::Span;

#[cfg(feature = "metrics")]
use crate::eth::codegen;
use crate::eth::executor::ExecutionMetrics;
use crate::eth::executor::ExecutionResult;
use crate::eth::executor::ExecutorConfig;
use crate::eth::executor::ExecutorError;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::TransactionExecutionInput;
use crate::eth::executor::TransactionExecutionOutput;
use crate::eth::executor::evm::Evm;
use crate::eth::miner::Miner;
use crate::eth::storage::JournalRecord;
use crate::eth::storage::StorageError;
use crate::eth::storage::StratusStorage;
use crate::eth::types::StratusError;
use crate::eth::types::TransactionInput;
use crate::eth::types::UnexpectedError;
use crate::ext::spawn_thread;
use crate::infra::tracing::warn_task_cancellation;
use crate::infra::tracing::warn_task_tx_closed;

const TASK_NAME: &str = "evm-tx-1";

type LocalTransactionResult = Result<ExecutionMetrics, StratusError>;
type LocalTransactionResponse = (Duration, LocalTransactionResult);

/// Serial worker that owns the transaction EVM and executes transaction tasks.
pub struct TransactionWorker {
    /// Task queue. `None` stops the worker after the tasks queued before it.
    task_tx: crossbeam_channel::Sender<Option<TransactionTask>>,

    /// Worker thread, joined by [`Self::shutdown`].
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl TransactionWorker {
    pub fn spawn(storage: Arc<StratusStorage>, miner: Arc<Miner>, config: &ExecutorConfig) -> Self {
        let (task_tx, task_rx) = crossbeam_channel::bounded::<Option<TransactionTask>>(4096);
        let config = *config;

        let thread = spawn_thread(TASK_NAME, move || {
            let mut evm = Evm::new_keeping_state(Arc::clone(&storage), &config);

            loop {
                let task = match task_rx.recv() {
                    Ok(Some(task)) => task,
                    Ok(None) => {
                        warn_task_cancellation(TASK_NAME);
                        return;
                    }
                    Err(_) => {
                        warn_task_tx_closed(TASK_NAME);
                        return;
                    }
                };
                #[cfg(feature = "dev")]
                if matches!(task.kind, TransactionTaskKind::RecreateEvm) {
                    evm = Evm::new_keeping_state(Arc::clone(&storage), &config);
                    continue;
                }
                if let Err(StratusError::Executor(ExecutorError::Panic { err: panic_err })) = task.execute(&storage, &miner, &mut evm) {
                    tracing::error!(?panic_err, "executor panicked; recreating EVM");
                    evm = Evm::new_keeping_state(Arc::clone(&storage), &config);
                }
            }
        });

        Self {
            task_tx,
            thread: Mutex::new(Some(thread)),
        }
    }

    /// Stops the worker after it executes the queued tasks and waits for it to finish.
    ///
    /// Tasks sent afterwards fail with a closed channel error.
    pub fn shutdown(&self) {
        let _ = self.task_tx.send(None);
        if let Some(thread) = self.thread.lock().take()
            && let Err(e) = thread.join()
        {
            tracing::error!(reason = ?e, "transaction worker panicked");
        }
    }

    /// Queues the recreation of the EVM, which starts again from the state of the temporary storage. Transactions
    /// sent afterwards execute with the new EVM.
    ///
    /// The dev endpoints that write state directly call it, since the EVM keeps the state of the last blocks.
    #[cfg(feature = "dev")]
    pub fn recreate_evm(&self) -> Result<(), StratusError> {
        let task = TransactionTask {
            span: Span::current(),
            kind: TransactionTaskKind::RecreateEvm,
        };
        Ok(self.task_tx.send(Some(task))?)
    }

    /// Executes and persists a local transaction, retrying state conflicts.
    #[timed(executor_local_transaction, labels(
        success = result.is_ok(),
        contract = |tx_input| codegen::contract_name(&tx_input.execution_info.to),
        function = |tx_input| codegen::function_sig(&tx_input.execution_info.input)
        )
    )]
    pub fn execute_local_transaction(&self, tx_input: TransactionInput, journal_record: Option<JournalRecord>) -> LocalTransactionResult {
        let (response_tx, response_rx) = oneshot::channel();
        self.task_tx.send(Some(TransactionTask::local(tx_input, journal_record, response_tx)))?;
        let Ok((execution_duration, result)) = response_rx.recv() else {
            return Err(UnexpectedError::ChannelClosed { channel: "evm" }.into());
        };

        stratus_metrics::timed_duration!(execution_duration);
        result
    }

    /// Executes a transaction and saves it to the pending block.
    ///
    /// A pending block finished during the execution rejects the save, and the transaction executes once more with the
    /// header of the next block.
    fn execute_local_transaction_attempts(
        storage: &StratusStorage,
        miner: &Miner,
        evm: &mut Evm,
        tx_input: TransactionInput,
        journal_record: Option<JournalRecord>,
    ) -> LocalTransactionResult {
        match Self::execute_local_transaction_attempt(storage, miner, evm, &tx_input, journal_record.as_ref()) {
            Err(err @ StratusError::Storage(StorageError::EvmInputMismatch { .. } | StorageError::TooLate)) => {
                tracing::warn!(%err, "failed to save execution, executing again.");
                Self::execute_local_transaction_attempt(storage, miner, evm, &tx_input, journal_record.as_ref())
            }
            result => result,
        }
    }

    /// Executes a transaction with the header of the pending block and saves it to that block.
    fn execute_local_transaction_attempt(
        storage: &StratusStorage,
        miner: &Miner,
        evm: &mut Evm,
        tx_input: &TransactionInput,
        journal_record: Option<&JournalRecord>,
    ) -> LocalTransactionResult {
        let evm_input = TransactionExecutionInput::create(tx_input, storage.read_pending_block_header());

        let (evm_result, evm_metrics) = evm.execute_transaction(evm_input.clone())?;
        let evm_result = TransactionExecutionOutput::try_from(evm_result)?;

        let tx_execution = TransactionExecution::new(tx_input.transaction_info, tx_input.signature, evm_input, evm_result.outcome);

        if let ExecutionResult::Reverted { reason } = &tx_execution.output.result {
            tracing::info!(?reason, "local transaction execution reverted");
            #[cfg(feature = "metrics")]
            {
                let contract = codegen::contract_name(&tx_input.execution_info.to);
                let function = codegen::function_sig(&tx_input.execution_info.input);
                stratus_metrics::inc_executor_local_transaction_reverts(contract, function, reason.0.as_ref());
            }
        }

        miner.save_execution(tx_execution, evm_result.state.clone(), journal_record)?;
        evm.keep_saved_state(evm_result.state);

        Ok(evm_metrics)
    }
}

struct TransactionTask {
    span: Span,
    kind: TransactionTaskKind,
}

impl TransactionTask {
    fn local(tx_input: TransactionInput, journal_record: Option<JournalRecord>, response_tx: oneshot::Sender<LocalTransactionResponse>) -> Self {
        Self {
            span: Span::current(),
            kind: TransactionTaskKind::Local {
                tx_input: Box::new(tx_input),
                journal_record,
                response_tx,
            },
        }
    }

    fn execute(self, storage: &StratusStorage, miner: &Miner, evm: &mut Evm) -> anyhow::Result<(), StratusError> {
        let Self { span, kind } = self;
        let _enter = span.enter();

        catch_unwind(AssertUnwindSafe(|| match kind {
            TransactionTaskKind::Local {
                tx_input,
                journal_record,
                response_tx,
            } => {
                let start = stratus_metrics::now();
                let result = TransactionWorker::execute_local_transaction_attempts(storage, miner, evm, *tx_input, journal_record);
                let response = (start.elapsed(), result);
                if let Err(e) = response_tx.send(response) {
                    tracing::error!(reason = ?e, "failed to send local transaction execution result");
                }
            }
            #[cfg(feature = "dev")]
            TransactionTaskKind::RecreateEvm => unreachable!("the worker loop recreates the EVM"),
        }))
        .map_err(|err| {
            ExecutorError::Panic {
                err: anyhow::anyhow!("{err:?}"),
            }
            .into()
        })
    }
}

enum TransactionTaskKind {
    Local {
        tx_input: Box<TransactionInput>,
        journal_record: Option<JournalRecord>,
        response_tx: oneshot::Sender<LocalTransactionResponse>,
    },
    #[cfg(feature = "dev")]
    RecreateEvm,
}
