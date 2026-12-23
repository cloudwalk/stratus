use alloy_primitives::U256;
use display_json::DebugAsJson;
use revm::Database;
use revm::context::TransactTo;

use crate::eth::executor::evm::types::EvmInput;
use crate::eth::executor::evm::types::ExecutionMetricsContext;
use crate::eth::executor::evm::types::GeneralRevm;
use crate::eth::executor::evm::types::execution_metrics::ExecutionKindLabel;
use crate::eth::types::Address;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
use crate::eth::types::Bytes;
use crate::eth::types::ChainId;
use crate::eth::types::Gas;
use crate::eth::types::Nonce;
use crate::eth::types::TargetState;
use crate::eth::types::TransactionInput;
use crate::eth::types::UnixTime;
use crate::eth::types::Wei;
use crate::ext::OptionExt;

/// EVM input data. Usually derived from a transaction or call.
#[derive(DebugAsJson, Clone, Default, serde::Serialize, PartialEq, Eq)]
#[cfg_attr(test, derive(fake::Dummy))]
pub struct TransactionExecutionInput {
    /// Operation party address.
    ///
    /// It can be:
    /// * Transaction signer when executing an `eth_sendRawTransaction`.
    /// * Placeholder when performing an `eth_call`
    /// * Not specified when performing an `eth_call`
    pub from: Address,

    /// Operation counterparty address.
    ///
    /// It can be:
    /// * Contract address when performing a function call.
    /// * Destination account address when transfering funds.
    /// * Not specified when deploying a contract.
    pub to: Option<Address>,

    /// Transfered amount from party to counterparty.
    ///
    /// Present only in native token transfers. When calling a contract function, the value is usually zero.
    pub value: Wei,

    /// Operation data.
    ///
    /// It can be:
    /// * Function ID and parameters when performing a contract function call.
    /// * Not specified when transfering funds.
    /// * Contract bytecode when deploying a contract.
    pub data: Bytes,

    /// Operation party nonce.
    ///
    /// It can be:
    /// * Required when executing an `eth_sendRawTransaction`.
    /// * Not specified when performing an `eth_call`.
    pub nonce: Nonce,

    /// Max gas consumption allowed for the transaction.
    pub gas_limit: Gas,

    /// Gas price paid by each unit of gas consumed by the transaction.
    pub gas_price: u128,

    /// Number of the block where the transaction will be or was included.
    pub block_number: BlockNumber,

    /// Timestamp of the block where the transaction will be or was included.
    pub block_timestamp: UnixTime,

    /// ID of the blockchain where the transaction will be or was included.
    ///
    /// If not specified, it will not be validated.
    pub chain_id: Option<ChainId>,
}

impl TransactionExecutionInput {
    /// Creates from a transaction that was sent to Stratus with `eth_sendRawTransaction` or during Importing.
    pub fn create(input: &TransactionInput, block_info: BlockInfo) -> Self {
        Self {
            from: input.signer(),
            to: input.execution_info.to,
            value: input.execution_info.value,
            data: input.execution_info.input.clone(),
            gas_limit: input.execution_info.gas_limit,
            gas_price: input.execution_info.gas_price,
            nonce: input.execution_info.nonce,
            block_number: block_info.number,
            block_timestamp: *block_info.timestamp,
            chain_id: input.execution_info.chain_id,
        }
    }
}

impl PartialEq<BlockInfo> for TransactionExecutionInput {
    fn eq(&self, other: &BlockInfo) -> bool {
        self.block_number == other.number && self.block_timestamp == *other.timestamp
    }
}

impl EvmInput for TransactionExecutionInput {
    const IS_CALL: bool = false;

    fn fill_block_env<DB: Database, I>(&self, evm: &mut GeneralRevm<DB, I>) {
        evm.block.timestamp = U256::from(*self.block_timestamp);
        evm.block.number = U256::from(self.block_number.as_u64());
        evm.block.basefee = 0;
    }

    fn fill_tx_env<DB: Database, I>(self, evm: &mut GeneralRevm<DB, I>, gas_limit: u64) {
        evm.tx.caller = self.from.into();
        evm.tx.kind = match self.to {
            Some(contract) => TransactTo::Call(contract.into()),
            None => TransactTo::Create,
        };
        evm.tx.gas_limit = gas_limit;
        evm.tx.gas_price = 0;
        evm.tx.chain_id = self.chain_id.map_into();
        evm.tx.nonce = self.nonce.into();
        evm.tx.data = self.data.into();
        evm.tx.value = self.value.into();
        evm.tx.gas_priority_fee = None;
    }

    fn target_state(&self) -> TargetState {
        TargetState::Pending
    }

    fn metrics_context(&self) -> ExecutionMetricsContext {
        ExecutionMetricsContext::new(self.target_state(), &self.to, &self.data, ExecutionKindLabel::Transaction)
    }
}
