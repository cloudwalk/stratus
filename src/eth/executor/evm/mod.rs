mod session;
pub mod types;
mod util;

use std::sync::Arc;

use alloy_rpc_types_trace::geth::GethDebugBuiltInTracerType;
use alloy_rpc_types_trace::geth::GethDebugTracerType;
use alloy_rpc_types_trace::geth::GethTrace;
use alloy_rpc_types_trace::geth::NoopFrame;
use anyhow::anyhow;
use revm::ExecuteCommitEvm;
use revm::ExecuteEvm;
use revm::InspectEvm;
use revm::context::result::ExecResultAndState;
use revm::context::result::ExecutionResult as RevmExecResult;
use revm::database::CacheDB;
use revm_inspectors::tracing::DebugInspector;
use revm_inspectors::tracing::DebugInspectorError;
use revm_inspectors::tracing::TransactionContext;
use session::RevmSession;
pub use types::GeneralRevm;
use util::default_trace;
use util::enhance_call_frame_errors;

use crate::eth::executor::ExecutionMetrics;
use crate::eth::executor::ExecutionResult;
use crate::eth::executor::ExecutorConfig;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::TransactionExecutionInput;
use crate::eth::executor::config::EvmConfig;
use crate::eth::executor::evm::types::EvmInput;
use crate::eth::executor::evm::types::InspectorInput;
use crate::eth::executor::evm::util::EvmExt;
use crate::eth::executor::evm::util::apply_input_profile;
use crate::eth::executor::evm::util::create_evm;
use crate::eth::rpc::BlockFilter;
use crate::eth::storage::StorageError;
use crate::eth::storage::StratusStorage;
use crate::eth::types::MinedData;
use crate::eth::types::StratusError;
use crate::eth::types::TargetState;

pub type RevmResultAndState = ExecResultAndState<RevmExecResult>;

/// Implementation of EVM using [`revm`](https://crates.io/crates/revm).
pub struct Evm {
    evm: GeneralRevm<RevmSession>,

    /// Executor EVM settings, kept so inspections can reexecute transactions at the transaction limit.
    evm_config: EvmConfig,
}

impl Evm {
    /// Creates a new instance of the Evm.
    pub fn new(storage: Arc<StratusStorage>, config: &ExecutorConfig) -> Self {
        tracing::info!(?config, "creating revm");

        let chain_id = config.executor_chain_id;

        Self {
            evm: create_evm(chain_id, config.evm.spec, RevmSession::new(storage)),
            evm_config: config.evm,
        }
    }

    /// Execute a transaction that deploys a contract or call a contract function.
    pub fn execute<Input: EvmInput>(&mut self, input: Input) -> Result<(RevmResultAndState, ExecutionMetrics), StratusError> {
        let metrics_context = input.metrics_context();

        apply_input_profile(&mut self.evm, Input::IS_CALL);
        let gas_limit = if Input::IS_CALL {
            self.evm_config.call_max_gas_limit
        } else {
            self.evm_config.transaction_max_gas_limit
        };

        self.evm.journaled_state.database.reset(input.target_state());
        input.fill_env(&mut self.evm, gas_limit);

        let tx = std::mem::take(&mut self.evm.tx);
        let evm_result = self.evm.transact(tx);

        let session = &mut self.evm.journaled_state.database;
        let storage_metrics = std::mem::take(&mut session.metrics);

        evm_result
            .inspect_err(|err| tracing::warn!(?err, "evm error"))
            .map_err(|err| err.into())
            .map(|execution| {
                let metrics = ExecutionMetrics::new(storage_metrics, (*execution.result.gas()).into(), metrics_context);
                (execution, metrics)
            })
    }

    /// Execute a transaction using a tracer.
    pub fn inspect(&mut self, input: InspectorInput) -> Result<GethTrace, StratusError> {
        let InspectorInput {
            tx_hash,
            opts,
            trace_unsuccessful_only,
        } = input;
        let tracer_type = opts.tracer.as_ref();

        if matches!(tracer_type, Some(GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::NoopTracer))) {
            return Ok(NoopFrame::default().into());
        }

        let (tx, mined_data): (TransactionExecution, Option<MinedData>) = self
            .evm
            .journaled_state
            .database
            .storage
            .read_transaction(tx_hash)?
            .ok_or_else(|| anyhow!("transaction not found: {tx_hash}"))?
            .into();

        // CREATE transactions need to be traced for blockscout to work correctly
        if tx.output.deployed_contract_address.is_none() && trace_unsuccessful_only && matches!(tx.output.result, ExecutionResult::Success) {
            return Ok(default_trace(tracer_type, tx));
        }

        let block = self
            .evm
            .journaled_state
            .database
            .storage
            .read_block(BlockFilter::Number(tx.input.block_number))?
            .ok_or_else(|| {
                StratusError::Storage(StorageError::BlockNotFound {
                    filter: BlockFilter::Number(tx.input.block_number),
                })
            })?;

        let block_hash = block.hash().0;
        let inspect_input: TransactionExecutionInput = tx.input;
        let target = inspect_input.block_number.prev().unwrap_or_default();
        self.evm.journaled_state.database.reset(TargetState::Past(target));

        let spec = self.evm.cfg.spec;

        let mut cache_db = CacheDB::new(&self.evm.journaled_state.database);
        let mut evm = create_evm(inspect_input.chain_id.unwrap_or_default().into(), spec, &mut cache_db);
        apply_input_profile(&mut evm, true);

        // Execute all transactions before target tx_hash
        for tx in block.transactions.into_iter() {
            if tx.info.hash == tx_hash {
                break;
            }
            let tx_input: TransactionExecutionInput = tx.execution.input;

            evm.fill_env(tx_input, self.evm_config.transaction_max_gas_limit);
            let tx = std::mem::take(&mut evm.tx);
            evm.transact_commit(tx)?;
        }

        let mut inspector = DebugInspector::new(opts).map_err(|err| anyhow!(err.to_string()))?;
        let mut evm = evm.with_inspector(&mut inspector);

        evm.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
        let tx: revm::context::TxEnv = std::mem::take(&mut evm.tx);
        let res = evm.inspect_tx(tx.clone())?;
        let block_env = evm.ctx.block;

        let tx_context = TransactionContext {
            block_hash: Some(block_hash),
            tx_index: mined_data.map(|data| data.index.0 as usize),
            tx_hash: Some(tx_hash.0),
        };

        let mut trace = inspector
            .get_result(Some(tx_context), &tx, &block_env, &res, &mut cache_db)
            .map_err(|err| match err {
                DebugInspectorError::Database(err) => err,
                err => anyhow!(err.to_string()).into(),
            })?;

        if let GethTrace::CallTracer(call_frame) = &mut trace {
            enhance_call_frame_errors(call_frame);
        }

        Ok(trace)
    }
}
