use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Arc;

use alloy_rpc_types_trace::geth::GethTrace;
use anyhow::anyhow;
use stratus_metrics as metrics;
use tracing::Span;

use crate::GlobalState;
use crate::eth::executor::ExecutionMetrics;
use crate::eth::executor::ExecutorConfig;
use crate::eth::executor::ExecutorError;
use crate::eth::executor::evm::Evm;
use crate::eth::executor::evm::EvmKind;
use crate::eth::executor::evm::RevmResultAndState;
use crate::eth::executor::evm::types::CallExecutionInput;
use crate::eth::executor::evm::types::EvmInput;
use crate::eth::executor::evm::types::InspectorInput;
use crate::eth::executor::pool_admission::PoolAdmission;
use crate::eth::executor::pool_admission::PoolPermit;
use crate::eth::storage::StratusStorage;
use crate::eth::types::StateError;
use crate::eth::types::StratusError;
use crate::eth::types::UnexpectedError;
use crate::ext::spawn_thread;
use crate::infra::tracing::warn_task_tx_closed;

/// Total capacity of the unified EVM pool task queue.
const TASK_QUEUE_CAPACITY: usize = 4096;

/// Manages the unified EVM pool: one shared set of workers serving every execution kind.
pub struct EvmWorkerPool {
    tx: crossbeam_channel::Sender<PoolTask>,
    admission: Arc<PoolAdmission>,
}

impl EvmWorkerPool {
    /// Spawns the unified EVM pool workers.
    pub fn spawn(storage: Arc<StratusStorage>, config: &ExecutorConfig) -> Self {
        let pool_config = config.pool;
        let (tx, rx) = crossbeam_channel::bounded::<PoolTask>(TASK_QUEUE_CAPACITY);
        let admission = Arc::new(PoolAdmission::new(pool_config));

        for worker_index in 1..=pool_config.evm_workers {
            let task_name = format!("evm-pool-{worker_index}");
            let worker_storage = Arc::clone(&storage);
            let worker_config = *config;
            let worker_rx = rx.clone();
            let thread_name = task_name.clone();
            spawn_thread(&thread_name, move || {
                Self::worker(&task_name, worker_storage, worker_config, worker_rx);
            });
        }

        // initialize the gauges so every kind series exists from startup
        for kind in [EvmKind::CallPresent, EvmKind::CallPast, EvmKind::Inspect] {
            metrics::set_executor_workers_busy(0, kind);
        }
        metrics::set_executor_workers_total(pool_config.evm_workers as u64);

        Self { tx, admission }
    }

    /// Executes a call in the specified route.
    pub fn execute<Output>(&self, input: CallExecutionInput) -> Result<(Output, ExecutionMetrics), StratusError>
    where
        Output: TryFrom<RevmResultAndState, Error = StratusError>,
    {
        let (execution_tx, execution_rx) = oneshot::channel::<Result<(RevmResultAndState, ExecutionMetrics), StratusError>>();

        let task = self.call_task(ExecutionTask::new(input, execution_tx))?;
        self.tx.send(task)?;

        match execution_rx.recv() {
            Ok(result) => {
                let (result, metrics) = result?;
                Ok((result.try_into()?, metrics))
            }
            Err(_) => Err(UnexpectedError::ChannelClosed { channel: "evm" }.into()),
        }
    }

    /// Executes a transaction inspection (debug_traceTransaction).
    pub fn inspect(&self, input: InspectorInput) -> Result<GethTrace, StratusError> {
        let (inspector_tx, inspector_rx) = oneshot::channel::<Result<GethTrace, StratusError>>();
        let task = self.inspect_task(InspectionTask::new(input, inspector_tx))?;
        let _ = self.tx.send(task);
        match inspector_rx.recv() {
            Ok(result) => result,
            Err(_) => Err(UnexpectedError::ChannelClosed { channel: "evm" }.into()),
        }
    }

    /// Creates a call task, acquiring an admission slot for it. Fails when the pool is shutting down.
    fn call_task(&self, task: ExecutionTask<CallExecutionInput>) -> Result<PoolTask, StateError> {
        let permit = self.admission.acquire(task.input.evm_kind())?;
        Ok(PoolTask {
            span: Span::current(),
            permit,
            task: PoolTaskKind::Call(task),
        })
    }

    /// Creates an inspection task, acquiring an admission slot for it. Fails when the pool is shutting down.
    fn inspect_task(&self, task: InspectionTask) -> Result<PoolTask, StateError> {
        let permit = self.admission.acquire(EvmKind::Inspect)?;
        Ok(PoolTask {
            span: Span::current(),
            permit,
            task: PoolTaskKind::Inspect(task),
        })
    }

    /// Function executed by the unified EVM pool worker threads.
    fn worker(task_name: &str, storage: Arc<StratusStorage>, config: ExecutorConfig, task_rx: crossbeam_channel::Receiver<PoolTask>) {
        let mut evm = Evm::new(Arc::clone(&storage), &config, EvmKind::CallPresent);

        while let Ok(task) = task_rx.recv() {
            if GlobalState::is_shutdown_warn(task_name) {
                return;
            }

            if let Err(StratusError::Executor(ExecutorError::Panic { err: panic_err })) = task.execute(&mut evm) {
                tracing::error!(?panic_err, "executor panicked; recreating EVM");
                evm = Evm::new(Arc::clone(&storage), &config, EvmKind::CallPresent);
            }
        }
        warn_task_tx_closed(task_name);
    }
}

#[derive(derive_new::new)]
struct ExecutionTask<Input: EvmInput> {
    input: Input,
    response_tx: oneshot::Sender<Result<(RevmResultAndState, ExecutionMetrics), StratusError>>,
}

#[derive(derive_new::new)]
struct InspectionTask {
    input: InspectorInput,
    response_tx: oneshot::Sender<Result<GethTrace, StratusError>>,
}

/// A task for the unified EVM pool.
struct PoolTask {
    span: Span,
    permit: PoolPermit,
    task: PoolTaskKind,
}

enum PoolTaskKind {
    Call(ExecutionTask<CallExecutionInput>),
    Inspect(InspectionTask),
}

impl PoolTask {
    /// Executes the task on the EVM. The admission slot is released when the task finishes.
    fn execute(self, evm: &mut Evm) -> anyhow::Result<(), StratusError> {
        let Self { span, permit, task } = self;
        let _enter = span.enter();
        let _busy = permit.evm_kind().mark_executor_pool_busy();

        catch_unwind(AssertUnwindSafe(move || match task {
            PoolTaskKind::Call(task) => task.execute(evm),
            PoolTaskKind::Inspect(task) => task.execute(evm),
        }))
        .map_err(|err| ExecutorError::Panic { err: anyhow!("{err:?}") }.into())
    }
}

impl<Input: EvmInput> ExecutionTask<Input> {
    fn execute(self, evm: &mut Evm) {
        if let Err(e) = self.response_tx.send(evm.execute(self.input)) {
            tracing::error!(reason = ?e, "failed to send evm task execution result");
        }
    }
}

impl InspectionTask {
    fn execute(self, evm: &mut Evm) {
        if let Err(e) = self.response_tx.send(evm.inspect(self.input)) {
            tracing::error!(reason = ?e, "failed to send evm task execution result");
        }
    }
}
