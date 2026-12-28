use alloy_primitives::U256;
use alloy_rpc_types_trace::geth::CallFrame;
use alloy_rpc_types_trace::geth::FourByteFrame;
use alloy_rpc_types_trace::geth::GethDebugBuiltInTracerType;
use alloy_rpc_types_trace::geth::GethDebugTracerType;
use alloy_rpc_types_trace::geth::GethTrace;
use alloy_rpc_types_trace::geth::NoopFrame;
use alloy_rpc_types_trace::geth::call::FlatCallFrame;
use alloy_rpc_types_trace::geth::mux::MuxFrame;
use revm::Context;
use revm::Database;
use revm::context::BlockEnv;
use revm::context::Evm as RevmEvm;
use revm::context::TransactTo;
use revm::context::TxEnv;
use revm::handler::EthPrecompiles;
use revm::handler::instructions::EthInstructions;
use revm::primitives::hardfork::SpecId;

use crate::eth::codegen;
use crate::eth::executor::TransactionExecution;
use crate::eth::executor::TransactionExecutionInput;
use crate::eth::executor::evm::GeneralRevm;
use crate::eth::types::Address;
use crate::ext::OptionExt;

pub fn default_trace(tracer_type: GethDebugTracerType, tx: TransactionExecution) -> GethTrace {
    match tracer_type {
        GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FourByteTracer) => FourByteFrame::default().into(),
        // HACK: Spoof empty call frame to prevent Blockscout from retrying unnecessary trace calls
        GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::CallTracer) => {
            let (typ, to) = match tx.input.to {
                Some(_) => ("CALL".to_string(), tx.input.to.map_into()),
                None => ("CREATE".to_string(), tx.output.deployed_contract_address.map_into()),
            };

            CallFrame {
                from: tx.input.from.into(),
                to,
                typ,
                ..Default::default()
            }
            .into()
        }
        GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::MuxTracer) => MuxFrame::default().into(),
        GethDebugTracerType::BuiltInTracer(GethDebugBuiltInTracerType::FlatCallTracer) => FlatCallFrame::default().into(),
        _ => NoopFrame::default().into(),
    }
}

/// Enhances a GethTrace with decoded error information.
pub fn enhance_trace_with_decoded_errors(trace: &mut GethTrace) {
    match trace {
        GethTrace::CallTracer(call_frame) => {
            enhance_call_frame_errors(call_frame);
        }
        _ => {
            // Other trace types don't have call frames with errors to decode
        }
    }
}

/// Enhances a single CallFrame and recursively enhances all nested calls.
fn enhance_call_frame_errors(frame: &mut CallFrame) {
    if let Some(error) = frame.error.as_ref()
        && let Some(decoded_error) = frame.output.as_ref().and_then(|output| codegen::error_sig_opt(output))
    {
        frame.revert_reason = Some(format!("{error}: {decoded_error}"));
    }

    for nested_call in frame.calls.iter_mut() {
        enhance_call_frame_errors(nested_call);
    }
}

pub trait TxEnvExt {
    fn fill_env(&mut self, input: TransactionExecutionInput, gas_limit: u64);
}

pub trait EvmExt {
    fn fill_env(&mut self, input: TransactionExecutionInput, gas_limit: u64);
}

impl<DB: Database, I> EvmExt for GeneralRevm<DB, I> {
    fn fill_env(&mut self, input: TransactionExecutionInput, gas_limit: u64) {
        self.block.fill_env(&input);
        self.tx.fill_env(input, gas_limit);
    }
}

impl TxEnvExt for TxEnv {
    fn fill_env(&mut self, input: TransactionExecutionInput, gas_limit: u64) {
        self.caller = input.from.into();
        self.kind = match input.to {
            Some(contract) => TransactTo::Call(contract.into()),
            None => TransactTo::Create,
        };
        self.gas_limit = gas_limit;
        self.gas_price = 0;
        self.chain_id = input.chain_id.map_into();
        self.nonce = input.nonce.into();
        self.data = input.data.into();
        self.value = input.value.into();
        self.gas_priority_fee = None;
    }
}

trait BlockEnvExt {
    fn fill_env(&mut self, input: &TransactionExecutionInput);
}

impl BlockEnvExt for BlockEnv {
    fn fill_env(&mut self, input: &TransactionExecutionInput) {
        self.timestamp = U256::from(*input.block_timestamp);
        self.number = U256::from(input.block_number.as_u64());
        self.basefee = 0;
    }
}

/// Applies an execution profile: call inputs skip the nonce, EIP-3607 and chain-id checks;
/// transaction inputs enforce them. Also aligns the EIP-7825 transaction gas limit cap with
/// the configured `max_gas_limit` so executions above 2^24 gas remain allowed when configured.
pub fn apply_input_profile<DB: Database, I>(evm: &mut GeneralRevm<DB, I>, is_call: bool, max_gas_limit: u64) {
    evm.cfg.tx_chain_id_check = !is_call;
    evm.cfg.disable_nonce_check = is_call;
    evm.cfg.disable_eip3607 = is_call;
    evm.cfg.tx_gas_limit_cap = Some(max_gas_limit);
}

/// Builds a revm EVM that enforces the nonce, EIP-3607 and chain-id checks; call executions
/// relax them per input with [`apply_input_profile`].
pub fn create_evm<DB: Database>(chain_id: u64, spec: SpecId, db: DB) -> GeneralRevm<DB> {
    let ctx = Context::new(db, spec)
        .modify_cfg_chained(|cfg_env| {
            cfg_env.chain_id = chain_id;
            cfg_env.spec = spec;
            cfg_env.limit_contract_initcode_size = None;
            cfg_env.max_blobs_per_tx = None;
            cfg_env.tx_gas_limit_cap = None;
            cfg_env.blob_base_fee_update_fraction = None;
            cfg_env.limit_contract_code_size = Some(usize::MAX);
            cfg_env.memory_limit = (1 << 32) - 1;
            cfg_env.disable_balance_check = false;
            cfg_env.disable_block_gas_limit = false;
            cfg_env.disable_eip3541 = false;
            cfg_env.disable_eip7623 = false;
            cfg_env.disable_base_fee = false;
            cfg_env.disable_fee_charge = false;
        })
        .modify_block_chained(|block_env: &mut BlockEnv| {
            block_env.beneficiary = Address::COINBASE.into();
        })
        .modify_tx_chained(|tx_env: &mut TxEnv| {
            tx_env.gas_priority_fee = None;
        });

    RevmEvm::new(ctx, EthInstructions::new_mainnet_with_spec(spec), EthPrecompiles::new(spec))
}

#[cfg(test)]
mod tests {
    use revm::ExecuteEvm;
    use revm::context::result::EVMError;
    use revm::context::result::ExecutionResult;
    use revm::context::result::InvalidTransaction;
    use revm::context::result::Output;
    use revm::database::CacheDB;
    use revm::database::EmptyDB;
    use revm::primitives::Address as RevmAddress;
    use revm::primitives::Bytes as RevmBytes;
    use revm::state::AccountInfo;
    use revm::state::Bytecode;

    use super::*;

    #[test]
    fn osaka_executes_clz_above_eip7825_cap() {
        let mut db = CacheDB::new(EmptyDB::default());
        let contract = RevmAddress::with_last_byte(0x42);
        // PUSH1 0x01, CLZ (EIP-7939), PUSH1 0x00, MSTORE, PUSH1 0x20, PUSH1 0x00, RETURN
        let bytecode = Bytecode::new_raw(RevmBytes::from_static(&[0x60, 0x01, 0x1e, 0x60, 0x00, 0x52, 0x60, 0x20, 0x60, 0x00, 0xf3]));
        db.insert_account_info(contract, AccountInfo::new(U256::ZERO, 0, bytecode.hash_slow(), bytecode));

        let max_gas_limit = 100_000_000;
        let mut evm = create_evm(2008, SpecId::OSAKA, db);
        apply_input_profile(&mut evm, true, max_gas_limit);

        let tx = TxEnv {
            caller: RevmAddress::with_last_byte(0x01),
            kind: TransactTo::Call(contract),
            gas_limit: max_gas_limit,
            gas_price: 0,
            ..Default::default()
        };

        let result = evm.transact(tx).expect("execution should succeed above EIP-7825 cap");
        match result.result {
            ExecutionResult::Success {
                output: Output::Call(bytes), ..
            } => {
                assert_eq!(bytes.as_ref(), U256::from(255u64).to_be_bytes::<32>().as_slice());
            }
            other => panic!("expected successful call output, got {other:?}"),
        }
    }

    #[test]
    fn osaka_rejects_tx_above_configured_max_gas_limit() {
        let db = CacheDB::new(EmptyDB::default());
        let max_gas_limit = 100_000_000;
        let mut evm = create_evm(2008, SpecId::OSAKA, db);
        apply_input_profile(&mut evm, false, max_gas_limit);

        let tx = TxEnv {
            caller: RevmAddress::with_last_byte(0x01),
            kind: TransactTo::Call(RevmAddress::with_last_byte(0x42)),
            gas_limit: max_gas_limit + 1,
            gas_price: 0,
            chain_id: Some(2008),
            ..Default::default()
        };

        let err = evm.transact(tx).expect_err("execution above configured cap should fail");
        assert!(
            matches!(err, EVMError::Transaction(InvalidTransaction::TxGasLimitGreaterThanCap { .. })),
            "expected TxGasLimitGreaterThanCap, got {err:?}"
        );
    }
}
