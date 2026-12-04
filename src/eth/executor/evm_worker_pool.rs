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
use crate::eth::executor::evm::RevmResultAndState;
use crate::eth::executor::evm::types::CallExecutionInput;
use crate::eth::executor::evm::types::EvmInput;
use crate::eth::executor::evm::types::InspectorInput;
use crate::eth::executor::pool_admission::Lane;
use crate::eth::executor::pool_admission::PoolAdmission;
use crate::eth::executor::pool_admission::PoolPermit;
use crate::eth::storage::StratusStorage;
use crate::eth::types::StratusError;
use crate::eth::types::UnexpectedError;
use crate::ext::spawn_thread;
use crate::infra::tracing::warn_task_tx_closed;

/// Total capacity of the unified EVM pool task queue.
const TASK_QUEUE_CAPACITY: usize = 4096;

/// Manages the unified EVM pool: one shared set of workers serving every execution kind.
pub struct EvmWorkerPool {
    tx: crossbeam_channel::Sender<QueuedTask>,
    admission: Arc<PoolAdmission>,
}

impl EvmWorkerPool {
    /// Spawns the unified EVM pool workers.
    pub fn spawn(storage: Arc<StratusStorage>, config: &ExecutorConfig) -> Self {
        let pool_config = config.pool;
        let (tx, rx) = crossbeam_channel::bounded::<QueuedTask>(TASK_QUEUE_CAPACITY);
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

        // initialize the gauges so every lane series exists from startup
        for lane in [Lane::CallPresent, Lane::CallPast, Lane::Inspector] {
            metrics::set_executor_workers_busy(0, lane);
        }
        metrics::set_executor_workers_total(pool_config.evm_workers as u64);

        Self { tx, admission }
    }

    /// Executes a call in the specified route.
    pub fn execute<Output>(&self, input: CallExecutionInput) -> Result<(Output, ExecutionMetrics), StratusError>
    where
        Output: TryFrom<RevmResultAndState, Error = StratusError>,
    {
        let permit = self.admission.acquire(input.target_state())?;
        let task = PoolTask::call(permit, input, &self.tx)?;

        match task.wait()? {
            PoolTaskResponse::Call((result, metrics)) => Ok((result.try_into()?, metrics)),
            PoolTaskResponse::Inspect(_) => unreachable!("a call task resolves with a call response"),
        }
    }

    /// Executes a transaction inspection (debug_traceTransaction).
    pub fn inspect(&self, input: InspectorInput) -> Result<GethTrace, StratusError> {
        let permit = self.admission.acquire_inspect()?;
        let task = PoolTask::inspect(permit, input, &self.tx)?;

        match task.wait()? {
            PoolTaskResponse::Inspect(trace) => Ok(trace),
            PoolTaskResponse::Call(_) => unreachable!("an inspection task resolves with an inspection response"),
        }
    }

    /// Function executed by the unified EVM pool worker threads.
    fn worker(task_name: &str, storage: Arc<StratusStorage>, config: ExecutorConfig, task_rx: crossbeam_channel::Receiver<QueuedTask>) {
        let mut evm = Evm::new(Arc::clone(&storage), &config, true);

        while let Ok(task) = task_rx.recv() {
            if GlobalState::is_shutdown_warn(task_name) {
                return;
            }

            if let Err(StratusError::Executor(ExecutorError::Panic { err: panic_err })) = task.execute(&mut evm) {
                tracing::error!(?panic_err, "executor panicked; recreating EVM");
                evm = Evm::new(Arc::clone(&storage), &config, true);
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

/// A task queued for execution on the unified EVM pool.
struct QueuedTask {
    span: Span,
    permit: PoolPermit,
    kind: QueuedTaskKind,
}

enum QueuedTaskKind {
    Call(ExecutionTask<CallExecutionInput>),
    Inspect(InspectionTask),
}

impl QueuedTask {
    /// Executes the task on the EVM. The admission slot is released when the task finishes.
    fn execute(self, evm: &mut Evm) -> anyhow::Result<(), StratusError> {
        let Self { span, permit, kind } = self;
        let _enter = span.enter();
        let _busy = permit.lane().mark_executor_pool_busy();

        catch_unwind(AssertUnwindSafe(move || match kind {
            QueuedTaskKind::Call(task) => task.execute(evm),
            QueuedTaskKind::Inspect(task) => task.execute(evm),
        }))
        .map_err(|err| ExecutorError::Panic { err: anyhow!("{err:?}") }.into())
    }
}

/// Result of a pool task, resolved by [`PoolTask::wait`].
enum PoolTaskResponse {
    Call((RevmResultAndState, ExecutionMetrics)),
    Inspect(GethTrace),
}

/// Handle of a pool task queued for execution. A task only exists holding an admission permit,
/// and the queue/response channels never leak out of this type.
enum PoolTask {
    Call(oneshot::Receiver<Result<(RevmResultAndState, ExecutionMetrics), StratusError>>),
    Inspect(oneshot::Receiver<Result<GethTrace, StratusError>>),
}

impl PoolTask {
    /// Queues a call for execution and returns a handle that resolves to its result.
    fn call(permit: PoolPermit, input: CallExecutionInput, queue: &crossbeam_channel::Sender<QueuedTask>) -> Result<Self, StratusError> {
        let (response_tx, response_rx) = oneshot::channel();
        let task = QueuedTask {
            span: Span::current(),
            permit,
            kind: QueuedTaskKind::Call(ExecutionTask::new(input, response_tx)),
        };
        queue.send(task)?;
        Ok(Self::Call(response_rx))
    }

    /// Queues an inspection for execution and returns a handle that resolves to its trace.
    fn inspect(permit: PoolPermit, input: InspectorInput, queue: &crossbeam_channel::Sender<QueuedTask>) -> Result<Self, StratusError> {
        let (response_tx, response_rx) = oneshot::channel();
        let task = QueuedTask {
            span: Span::current(),
            permit,
            kind: QueuedTaskKind::Inspect(InspectionTask::new(input, response_tx)),
        };
        queue.send(task)?;
        Ok(Self::Inspect(response_rx))
    }

    /// Waits for the queued task to finish. A lost worker maps to a closed-channel error.
    fn wait(self) -> Result<PoolTaskResponse, StratusError> {
        match self {
            Self::Call(response_rx) => {
                let result = response_rx.recv().map_err(|_| UnexpectedError::ChannelClosed { channel: "evm" })?;
                Ok(PoolTaskResponse::Call(result?))
            }
            Self::Inspect(response_rx) => {
                let result = response_rx.recv().map_err(|_| UnexpectedError::ChannelClosed { channel: "evm" })?;
                Ok(PoolTaskResponse::Inspect(result?))
            }
        }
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
