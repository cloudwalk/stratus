mod session;
pub mod types;
mod util;

use std::sync::Arc;

use alloy_consensus::transaction::TransactionInfo;
use alloy_rpc_types_trace::geth::FourByteFrame;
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
use revm_inspectors::tracing::FourByteInspector;
use revm_inspectors::tracing::MuxInspector;
use revm_inspectors::tracing::TracingInspector;
use revm_inspectors::tracing::TracingInspectorConfig;
use revm_inspectors::tracing::js::JsInspector;
use session::RevmSession;
pub use types::GeneralRevm;
use util::default_trace;
use util::enhance_trace_with_decoded_errors;

use crate::eth::executor::ExecutionMetrics;
use crate::eth::executor::ExecutionResult;
use crate::eth::executor::ExecutorConfig;
use crate::eth::executor::State;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::TransactionExecutionInput;
use crate::eth::executor::config::EvmConfig;
use crate::eth::executor::evm::types::EvmInput;
use crate::eth::executor::evm::types::InspectorInput;
use crate::eth::executor::evm::util::EvmExt;
use crate::eth::executor::evm::util::apply_input_profile;
use crate::eth::executor::evm::util::create_evm;
use crate::eth::executor::types::state::Complete;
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
        Self::with_session(RevmSession::new(storage), config)
    }

    /// Creates the Evm of the transaction executor, which keeps the pending state between transactions.
    pub fn new_keeping_state(storage: Arc<StratusStorage>, config: &ExecutorConfig) -> Self {
        Self::with_session(RevmSession::new_keeping_state(storage), config)
    }

    fn with_session(session: RevmSession, config: &ExecutorConfig) -> Self {
        tracing::info!(?config, "creating revm");

        let chain_id = config.executor_chain_id;

        Self {
            evm: create_evm(chain_id, config.evm.spec, session),
            evm_config: config.evm,
        }
    }

    /// Executes a transaction of the pending block, reading the kept pending state.
    pub fn execute_transaction(&mut self, input: TransactionExecutionInput) -> Result<(RevmResultAndState, ExecutionMetrics), StratusError> {
        self.evm.journaled_state.database.begin_transaction(input.block_number);
        self.execute(input)
    }

    /// Keeps the state of a transaction saved to the pending block.
    pub fn keep_saved_state(&mut self, state: State<Complete>) {
        self.evm.journaled_state.database.keep_saved_state(state);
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
        let tracer_type = opts.tracer.ok_or_else(|| anyhow!("no tracer type provided"))?;

        if matches!(tracer_type, GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::NoopTracer)) {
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

        let tx_info = TransactionInfo {
            block_hash: Some(block.hash().0.0.into()),
            block_timestamp: Some(*block.timestamp()),
            hash: Some(tx_hash.0.0.into()),
            index: mined_data.map(|data| data.index.into()),
            block_number: Some(block.number().as_u64()),
            base_fee: None,
        };
        let inspect_input: TransactionExecutionInput = tx.input;
        let target = inspect_input.block_number.prev().unwrap_or_default();
        self.evm.journaled_state.database.reset(TargetState::Past(target));

        let spec = self.evm.cfg.spec;

        let mut cache_db = CacheDB::new(&self.evm.journaled_state.database);
        let mut evm = create_evm(inspect_input.chain_id.unwrap_or_default().into(), spec, &mut cache_db);
        apply_input_profile(&mut evm, true);

        // Execute all transactions before target tx_hash
        for tx in block.transactions.into_values() {
            if tx.info.hash == tx_hash {
                break;
            }
            let tx_input: TransactionExecutionInput = tx.execution.input;

            evm.fill_env(tx_input, self.evm_config.transaction_max_gas_limit);
            let tx = std::mem::take(&mut evm.tx);
            evm.transact_commit(tx)?;
        }

        let trace_result: GethTrace = match tracer_type {
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer) => {
                let mut inspector = FourByteInspector::default();
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                evm_with_inspector.inspect_tx(tx)?;
                FourByteFrame::from(&inspector).into()
            }
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer) => {
                let call_config = opts.tracer_config.into_call_config()?;
                let mut inspector = TracingInspector::new(TracingInspectorConfig::from_geth_call_config(&call_config));
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                let res = evm_with_inspector.inspect_tx(tx)?;
                let mut trace = inspector.geth_builder().geth_call_traces(call_config, res.result.tx_gas_used()).into();
                enhance_trace_with_decoded_errors(&mut trace);
                trace
            }
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::PreStateTracer) => {
                let prestate_config = opts.tracer_config.into_pre_state_config()?;
                let mut inspector = TracingInspector::new(TracingInspectorConfig::from_geth_prestate_config(&prestate_config));
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                let res = evm_with_inspector.inspect_tx(tx)?;

                inspector.geth_builder().geth_prestate_traces(&res, &prestate_config, &cache_db)?.into()
            }
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::NoopTracer) => NoopFrame::default().into(),
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::MuxTracer) => {
                let mux_config = opts.tracer_config.into_mux_config()?;
                let mut inspector = MuxInspector::try_from_config(mux_config).map_err(|e| anyhow!(e))?;
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                let res = evm_with_inspector.inspect_tx(tx)?;
                inspector.try_into_mux_frame(&res, &cache_db, tx_info)?.into()
            }
            GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FlatCallTracer) => {
                let flat_call_config = opts.tracer_config.into_flat_call_config()?;
                let mut inspector = TracingInspector::new(TracingInspectorConfig::from_flat_call_config(&flat_call_config));
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                let res = evm_with_inspector.inspect_tx(tx)?;
                inspector
                    .with_transaction_gas_limit(res.result.tx_gas_used())
                    .into_parity_builder()
                    .into_localized_transaction_traces(tx_info)
                    .into()
            }
            GethDebugTracerType::JsTracer(code) => {
                let mut inspector = JsInspector::new(code, opts.tracer_config.into_json()).map_err(|e| anyhow!(e.to_string()))?;
                let mut evm_with_inspector = evm.with_inspector(&mut inspector);
                evm_with_inspector.fill_env(inspect_input, self.evm_config.transaction_max_gas_limit);
                let tx = std::mem::take(&mut evm_with_inspector.tx);
                let block = std::mem::take(&mut evm_with_inspector.block);
                let res = evm_with_inspector.inspect_tx(tx.clone())?;
                GethTrace::JS(inspector.json_result(res, &tx, &block, &cache_db).map_err(|e| anyhow!(e.to_string()))?)
            }
            GethDebugTracerType::BuiltInTracer(tracer) => {
                return Err(anyhow!("tracer {tracer:?} is not implemented").into());
            }
        };

        Ok(trace_result)
    }
}
