use revm::Context;
use revm::Journal;
use revm::context::BlockEnv;
use revm::context::CfgEnv;
use revm::context::Evm as RevmEvm;
use revm::context::TxEnv;
use revm::handler::EthFrame;
use revm::handler::EthPrecompiles;
use revm::handler::instructions::EthInstructions;
use revm::interpreter::interpreter::EthInterpreter;

mod execution_metrics;
mod input;
mod output;

pub use execution_metrics::ExecutionMetrics;
pub use execution_metrics::ExecutionMetricsContext;
pub use execution_metrics::StorageMetrics;
pub use input::EvmInput;
pub use input::call_execution::CallExecutionInput;
pub use input::inspector::InspectorInput;
pub use input::transaction_execution::TransactionExecutionInput;
pub use output::access_list::AccessListOutput;
pub use output::call_execution::CallExecutionOutput;
pub use output::transaction_execution::TransactionExecutionOutput;
pub use output::transaction_execution::TransactionExecutionResult;

pub type ContextWithDB<DB> = Context<BlockEnv, TxEnv, CfgEnv, DB, Journal<DB>>;
pub type GeneralRevm<DB, I = ()> = RevmEvm<ContextWithDB<DB>, I, EthInstructions<EthInterpreter, ContextWithDB<DB>>, EthPrecompiles, EthFrame>;
