use revm::Database;

use crate::eth::executor::evm::GeneralRevm;
use crate::eth::executor::evm::types::ExecutionMetricsContext;
use crate::eth::types::TargetState;

pub mod call_execution;
pub mod inspector;
pub mod transaction_execution;

pub trait EvmInput: Default + Clone {
    /// Whether executions of this input follow the call profile: they use the call gas limit and
    /// skip the nonce, EIP-3607 and chain-id checks; transaction inputs enforce them.
    const IS_CALL: bool;

    fn target_state(&self) -> TargetState;

    fn metrics_context(&self) -> ExecutionMetricsContext;

    fn fill_tx_env<DB: Database, I>(self, evm: &mut GeneralRevm<DB, I>, gas_limit: u64);

    fn fill_block_env<DB: Database, I>(&self, evm: &mut GeneralRevm<DB, I>);

    fn fill_env<DB: Database, I>(self, evm: &mut GeneralRevm<DB, I>, gas_limit: u64) {
        self.fill_block_env(evm);
        self.fill_tx_env(evm, gas_limit);
    }
}
