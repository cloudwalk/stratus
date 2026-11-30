//! Single source of truth for every JSON-RPC method name exposed by the server.
//!
//! The serialized value of each variant is the exact wire name, so parsing a request method and
//! registering a handler can never drift apart: both are driven by this enum and guarded by the
//! `register_methods_matches_enum` test in `server.rs`.

use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;

use jsonrpsee::Extensions;
use jsonrpsee::IntoResponse;
use jsonrpsee::server::RpcModule;
use jsonrpsee::types::Params;
use stratus_macros::RegistrationKind;
use strum::Display;
use strum::EnumIter;
use strum::EnumString;
use strum::IntoStaticStr;

use crate::eth::rpc::RpcContext;
use crate::eth::rpc::server::debug_trace_transaction;
use crate::eth::rpc::server::dispatch_exporter_method;
use crate::eth::rpc::server::eth_accounts;
use crate::eth::rpc::server::eth_block_number;
use crate::eth::rpc::server::eth_call;
use crate::eth::rpc::server::eth_chain_id;
use crate::eth::rpc::server::eth_estimate_gas;
use crate::eth::rpc::server::eth_gas_price;
use crate::eth::rpc::server::eth_get_balance;
use crate::eth::rpc::server::eth_get_block_by_hash;
use crate::eth::rpc::server::eth_get_block_by_number;
use crate::eth::rpc::server::eth_get_code;
use crate::eth::rpc::server::eth_get_logs;
use crate::eth::rpc::server::eth_get_storage_at;
use crate::eth::rpc::server::eth_get_transaction_by_hash;
use crate::eth::rpc::server::eth_get_transaction_count;
use crate::eth::rpc::server::eth_get_transaction_receipt;
use crate::eth::rpc::server::eth_get_uncle_by_block_hash_and_index;
use crate::eth::rpc::server::eth_subscribe;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::evm_mine;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::evm_set_next_block_timestamp;
use crate::eth::rpc::server::net_listening;
use crate::eth::rpc::server::net_version;
use crate::eth::rpc::server::stratus_access_list;
use crate::eth::rpc::server::stratus_block_client;
use crate::eth::rpc::server::stratus_call;
use crate::eth::rpc::server::stratus_change_miner_mode;
use crate::eth::rpc::server::stratus_change_to_follower;
use crate::eth::rpc::server::stratus_change_to_leader;
use crate::eth::rpc::server::stratus_clear_blocked_clients;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_clear_cache;
use crate::eth::rpc::server::stratus_config;
use crate::eth::rpc::server::stratus_disable_miner;
use crate::eth::rpc::server::stratus_disable_restart_on_unhealthy;
use crate::eth::rpc::server::stratus_disable_transactions;
use crate::eth::rpc::server::stratus_disable_unknown_clients;
use crate::eth::rpc::server::stratus_emit_block_events;
use crate::eth::rpc::server::stratus_enable_miner;
use crate::eth::rpc::server::stratus_enable_restart_on_unhealthy;
use crate::eth::rpc::server::stratus_enable_transactions;
use crate::eth::rpc::server::stratus_enable_unknown_clients;
use crate::eth::rpc::server::stratus_get_block_and_receipts;
use crate::eth::rpc::server::stratus_get_block_by_timestamp;
use crate::eth::rpc::server::stratus_get_block_with_changes;
use crate::eth::rpc::server::stratus_get_subscriptions;
use crate::eth::rpc::server::stratus_get_transaction_result;
use crate::eth::rpc::server::stratus_health;
use crate::eth::rpc::server::stratus_init_importer;
use crate::eth::rpc::server::stratus_pending_transactions_count;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_reset;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_set_balance;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_set_code;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_set_nonce;
#[cfg(feature = "dev")]
use crate::eth::rpc::server::stratus_set_storage_at;
use crate::eth::rpc::server::stratus_shutdown_importer;
use crate::eth::rpc::server::stratus_state;
use crate::eth::rpc::server::stratus_unblock_client;
use crate::eth::rpc::server::stratus_version;
use crate::eth::rpc::server::web3_client_version;

/// Every RPC method handled by the Stratus JSON-RPC server.
///
/// Registration loops over all variants of this enum ([`RpcMethod::register`]) and the compiler
/// enforces an arm for each one, so a new variant cannot be introduced without being registered
/// (or explicitly marked as a skip). The wire name and the registration kind are declared once,
/// on the variant.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, EnumString, EnumIter, IntoStaticStr, Display, RegistrationKind)]
pub enum RpcMethod {
    // middleware-intercepted methods
    #[strum(serialize = "eth_sendRawTransaction")]
    #[kind(RegistrationKind::Middleware)]
    EthSendRawTransaction,
    #[strum(serialize = "stratus_sendRawTransactionAndGetReceipt")]
    #[kind(RegistrationKind::Middleware)]
    StratusSendRawTransactionAndGetReceipt,

    // stratus health
    #[strum(serialize = "stratus_health")]
    #[kind(RegistrationKind::Async)]
    StratusHealth,

    // dev mode methods
    #[cfg(feature = "dev")]
    #[strum(serialize = "evm_setNextBlockTimestamp")]
    #[kind(RegistrationKind::Blocking)]
    EvmSetNextBlockTimestamp,
    #[cfg(feature = "dev")]
    #[strum(serialize = "evm_mine")]
    #[kind(RegistrationKind::Blocking)]
    EvmMine,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_reset")]
    #[kind(RegistrationKind::Blocking)]
    HardhatReset,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_reset")]
    #[kind(RegistrationKind::Blocking)]
    StratusReset,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setStorageAt")]
    #[kind(RegistrationKind::Blocking)]
    HardhatSetStorageAt,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setStorageAt")]
    #[kind(RegistrationKind::Blocking)]
    StratusSetStorageAt,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setNonce")]
    #[kind(RegistrationKind::Blocking)]
    HardhatSetNonce,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setNonce")]
    #[kind(RegistrationKind::Blocking)]
    StratusSetNonce,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setBalance")]
    #[kind(RegistrationKind::Blocking)]
    HardhatSetBalance,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setBalance")]
    #[kind(RegistrationKind::Blocking)]
    StratusSetBalance,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setCode")]
    #[kind(RegistrationKind::Blocking)]
    HardhatSetCode,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setCode")]
    #[kind(RegistrationKind::Blocking)]
    StratusSetCode,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_clearCache")]
    #[kind(RegistrationKind::Blocking)]
    StratusClearCache,

    // stratus admin
    #[strum(serialize = "stratus_enableTransactions")]
    #[kind(RegistrationKind::Sync)]
    StratusEnableTransactions,
    #[strum(serialize = "stratus_disableTransactions")]
    #[kind(RegistrationKind::Sync)]
    StratusDisableTransactions,
    #[strum(serialize = "stratus_enableMiner")]
    #[kind(RegistrationKind::Sync)]
    StratusEnableMiner,
    #[strum(serialize = "stratus_disableMiner")]
    #[kind(RegistrationKind::Blocking)]
    StratusDisableMiner,
    #[strum(serialize = "stratus_enableUnknownClients")]
    #[kind(RegistrationKind::Sync)]
    StratusEnableUnknownClients,
    #[strum(serialize = "stratus_disableUnknownClients")]
    #[kind(RegistrationKind::Sync)]
    StratusDisableUnknownClients,
    #[strum(serialize = "stratus_blockClient")]
    #[kind(RegistrationKind::Sync)]
    StratusBlockClient,
    #[strum(serialize = "stratus_unblockClient")]
    #[kind(RegistrationKind::Sync)]
    StratusUnblockClient,
    #[strum(serialize = "stratus_clearBlockedClients")]
    #[kind(RegistrationKind::Sync)]
    StratusClearBlockedClients,
    #[strum(serialize = "stratus_enableRestartOnUnhealthy")]
    #[kind(RegistrationKind::Sync)]
    StratusEnableRestartOnUnhealthy,
    #[strum(serialize = "stratus_disableRestartOnUnhealthy")]
    #[kind(RegistrationKind::Sync)]
    StratusDisableRestartOnUnhealthy,
    #[strum(serialize = "stratus_changeToLeader")]
    #[kind(RegistrationKind::Async)]
    StratusChangeToLeader,
    #[strum(serialize = "stratus_changeToFollower")]
    #[kind(RegistrationKind::Async)]
    StratusChangeToFollower,
    #[strum(serialize = "stratus_initImporter")]
    #[kind(RegistrationKind::Async)]
    StratusInitImporter,
    #[strum(serialize = "stratus_shutdownImporter")]
    #[kind(RegistrationKind::Async)]
    StratusShutdownImporter,
    #[strum(serialize = "stratus_changeMinerMode")]
    #[kind(RegistrationKind::Async)]
    StratusChangeMinerMode,
    #[strum(serialize = "stratus_emitBlockEvents")]
    #[kind(RegistrationKind::Async)]
    StratusEmitBlockEvents,

    // stratus state
    #[strum(serialize = "stratus_version")]
    #[kind(RegistrationKind::Sync)]
    StratusVersion,
    #[strum(serialize = "stratus_config")]
    #[kind(RegistrationKind::Sync)]
    StratusConfig,
    #[strum(serialize = "stratus_state")]
    #[kind(RegistrationKind::Sync)]
    StratusState,

    #[strum(serialize = "stratus_getSubscriptions")]
    #[kind(RegistrationKind::Async)]
    StratusGetSubscriptions,
    #[strum(serialize = "stratus_pendingTransactionsCount")]
    #[kind(RegistrationKind::Sync)]
    StratusPendingTransactionsCount,

    // blockchain
    #[strum(serialize = "net_version")]
    #[kind(RegistrationKind::Sync)]
    NetVersion,
    #[strum(serialize = "net_listening")]
    #[kind(RegistrationKind::Async)]
    NetListening,
    #[strum(serialize = "eth_chainId")]
    #[kind(RegistrationKind::Sync)]
    EthChainId,
    #[strum(serialize = "web3_clientVersion")]
    #[kind(RegistrationKind::Sync)]
    Web3ClientVersion,

    // gas
    #[strum(serialize = "eth_gasPrice")]
    #[kind(RegistrationKind::Sync)]
    EthGasPrice,

    // stratus importing helpers
    // dispatched to the dedicated exporter runtime, so importer requests cannot stall behind a
    // saturated main blocking pool (which makes followers fall behind)
    #[strum(serialize = "stratus_getBlockAndReceipts")]
    #[kind(RegistrationKind::Async)]
    StratusGetBlockAndReceipts,
    #[strum(serialize = "stratus_getBlockWithChanges")]
    #[kind(RegistrationKind::Async)]
    StratusGetBlockWithChanges,

    // block
    // `eth_blockNumber` is on the follower sync critical path (polled every sync interval), so it
    // is also dispatched to the dedicated exporter runtime
    #[strum(serialize = "eth_blockNumber")]
    #[kind(RegistrationKind::Async)]
    EthBlockNumber,
    #[strum(serialize = "eth_getBlockByNumber")]
    #[kind(RegistrationKind::Blocking)]
    EthGetBlockByNumber,
    #[strum(serialize = "eth_getBlockByHash")]
    #[kind(RegistrationKind::Blocking)]
    EthGetBlockByHash,
    #[strum(serialize = "stratus_getBlockByTimestamp")]
    #[kind(RegistrationKind::Blocking)]
    StratusGetBlockByTimestamp,
    #[strum(serialize = "eth_getUncleByBlockHashAndIndex")]
    #[kind(RegistrationKind::Sync)]
    EthGetUncleByBlockHashAndIndex,

    // transactions
    #[strum(serialize = "eth_getTransactionByHash")]
    #[kind(RegistrationKind::Blocking)]
    EthGetTransactionByHash,
    #[strum(serialize = "eth_getTransactionReceipt")]
    #[kind(RegistrationKind::Blocking)]
    EthGetTransactionReceipt,
    #[strum(serialize = "eth_estimateGas")]
    #[kind(RegistrationKind::Blocking)]
    EthEstimateGas,
    #[strum(serialize = "eth_call")]
    #[kind(RegistrationKind::Blocking)]
    EthCall,
    #[strum(serialize = "stratus_call")]
    #[kind(RegistrationKind::Blocking)]
    StratusCall,
    #[strum(serialize = "stratus_accessList")]
    #[kind(RegistrationKind::Blocking)]
    StratusAccessList,
    #[strum(serialize = "stratus_getTransactionResult")]
    #[kind(RegistrationKind::Blocking)]
    StratusGetTransactionResult,
    #[strum(serialize = "debug_traceTransaction")]
    #[kind(RegistrationKind::Blocking)]
    DebugTraceTransaction,

    // logs
    #[strum(serialize = "eth_getLogs")]
    #[kind(RegistrationKind::Blocking)]
    EthGetLogs,

    // account
    #[strum(serialize = "eth_accounts")]
    #[kind(RegistrationKind::Sync)]
    EthAccounts,
    #[strum(serialize = "eth_getTransactionCount")]
    #[kind(RegistrationKind::Blocking)]
    EthGetTransactionCount,
    #[strum(serialize = "eth_getBalance")]
    #[kind(RegistrationKind::Blocking)]
    EthGetBalance,
    #[strum(serialize = "eth_getCode")]
    #[kind(RegistrationKind::Blocking)]
    EthGetCode,

    // storage
    #[strum(serialize = "eth_getStorageAt")]
    #[kind(RegistrationKind::Blocking)]
    EthGetStorageAt,

    // subscriptions
    #[strum(serialize = "eth_subscribe")]
    #[kind(RegistrationKind::Subscription)]
    EthSubscribe,
    #[strum(serialize = "eth_unsubscribe")]
    #[kind(RegistrationKind::Subscription)]
    EthUnsubscribe,
}

impl RpcMethod {
    /// Exact JSON-RPC wire name of the method.
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Registers this method's handler on the module, dispatching to the jsonrpsee flavor its
    /// [`RegistrationKind`] declares.
    ///
    /// The exhaustive match guarantees every variant is either registered here or explicitly
    /// skipped: the middleware-intercepted transaction submission pair is a no-op and
    /// `eth_unsubscribe` is registered as a side effect of the `eth_subscribe` subscription.
    pub fn register(self, module: &mut RpcModule<RpcContext>) -> anyhow::Result<()> {
        match self {
            RpcMethod::EthSendRawTransaction | RpcMethod::StratusSendRawTransactionAndGetReceipt => {}
            RpcMethod::EthUnsubscribe => {}

            RpcMethod::StratusHealth => {
                module.register_async(self, stratus_health)?;
            }

            RpcMethod::StratusEnableTransactions => {
                module.register(self, stratus_enable_transactions)?;
            }
            RpcMethod::StratusDisableTransactions => {
                module.register(self, stratus_disable_transactions)?;
            }
            RpcMethod::StratusEnableMiner => {
                module.register(self, stratus_enable_miner)?;
            }
            RpcMethod::StratusDisableMiner => {
                module.register_blocking(self, stratus_disable_miner)?;
            }
            RpcMethod::StratusEnableUnknownClients => {
                module.register(self, stratus_enable_unknown_clients)?;
            }
            RpcMethod::StratusDisableUnknownClients => {
                module.register(self, stratus_disable_unknown_clients)?;
            }
            RpcMethod::StratusBlockClient => {
                module.register(self, stratus_block_client)?;
            }
            RpcMethod::StratusUnblockClient => {
                module.register(self, stratus_unblock_client)?;
            }
            RpcMethod::StratusClearBlockedClients => {
                module.register(self, stratus_clear_blocked_clients)?;
            }
            RpcMethod::StratusEnableRestartOnUnhealthy => {
                module.register(self, stratus_enable_restart_on_unhealthy)?;
            }
            RpcMethod::StratusDisableRestartOnUnhealthy => {
                module.register(self, stratus_disable_restart_on_unhealthy)?;
            }
            RpcMethod::StratusChangeToLeader => {
                module.register_async(self, stratus_change_to_leader)?;
            }
            RpcMethod::StratusChangeToFollower => {
                module.register_async(self, stratus_change_to_follower)?;
            }
            RpcMethod::StratusInitImporter => {
                module.register_async(self, stratus_init_importer)?;
            }
            RpcMethod::StratusShutdownImporter => {
                module.register_async(self, stratus_shutdown_importer)?;
            }
            RpcMethod::StratusChangeMinerMode => {
                module.register_async(self, stratus_change_miner_mode)?;
            }
            RpcMethod::StratusEmitBlockEvents => {
                module.register_async(self, stratus_emit_block_events)?;
            }

            RpcMethod::StratusVersion => {
                module.register(self, stratus_version)?;
            }
            RpcMethod::StratusConfig => {
                module.register(self, stratus_config)?;
            }
            RpcMethod::StratusState => {
                module.register(self, stratus_state)?;
            }
            RpcMethod::StratusGetSubscriptions => {
                module.register_async(self, stratus_get_subscriptions)?;
            }
            RpcMethod::StratusPendingTransactionsCount => {
                module.register(self, stratus_pending_transactions_count)?;
            }

            RpcMethod::NetVersion => {
                module.register(self, net_version)?;
            }
            RpcMethod::NetListening => {
                module.register_async(self, net_listening)?;
            }
            RpcMethod::EthChainId => {
                module.register(self, eth_chain_id)?;
            }
            RpcMethod::Web3ClientVersion => {
                module.register(self, web3_client_version)?;
            }

            RpcMethod::EthGasPrice => {
                module.register(self, eth_gas_price)?;
            }

            RpcMethod::StratusGetBlockAndReceipts => {
                module.register_async(self, |params, ctx, ext| {
                    dispatch_exporter_method(stratus_get_block_and_receipts, params, ctx, ext)
                })?;
            }
            RpcMethod::StratusGetBlockWithChanges => {
                module.register_async(self, |params, ctx, ext| {
                    dispatch_exporter_method(stratus_get_block_with_changes, params, ctx, ext)
                })?;
            }
            RpcMethod::EthBlockNumber => {
                module.register_async(self, |params, ctx, ext| dispatch_exporter_method(eth_block_number, params, ctx, ext))?;
            }

            RpcMethod::EthGetBlockByNumber => {
                module.register_blocking(self, eth_get_block_by_number)?;
            }
            RpcMethod::EthGetBlockByHash => {
                module.register_blocking(self, eth_get_block_by_hash)?;
            }
            RpcMethod::StratusGetBlockByTimestamp => {
                module.register_blocking(self, stratus_get_block_by_timestamp)?;
            }
            RpcMethod::EthGetUncleByBlockHashAndIndex => {
                module.register(self, eth_get_uncle_by_block_hash_and_index)?;
            }

            RpcMethod::EthGetTransactionByHash => {
                module.register_blocking(self, eth_get_transaction_by_hash)?;
            }
            RpcMethod::EthGetTransactionReceipt => {
                module.register_blocking(self, eth_get_transaction_receipt)?;
            }
            RpcMethod::EthEstimateGas => {
                module.register_blocking(self, eth_estimate_gas)?;
            }
            RpcMethod::EthCall => {
                module.register_blocking(self, eth_call)?;
            }
            RpcMethod::StratusCall => {
                module.register_blocking(self, stratus_call)?;
            }
            RpcMethod::StratusAccessList => {
                module.register_blocking(self, stratus_access_list)?;
            }
            RpcMethod::StratusGetTransactionResult => {
                module.register_blocking(self, stratus_get_transaction_result)?;
            }
            RpcMethod::DebugTraceTransaction => {
                module.register_blocking(self, debug_trace_transaction)?;
            }

            RpcMethod::EthGetLogs => {
                module.register_blocking(self, eth_get_logs)?;
            }

            RpcMethod::EthAccounts => {
                module.register(self, eth_accounts)?;
            }
            RpcMethod::EthGetTransactionCount => {
                module.register_blocking(self, eth_get_transaction_count)?;
            }
            RpcMethod::EthGetBalance => {
                module.register_blocking(self, eth_get_balance)?;
            }
            RpcMethod::EthGetCode => {
                module.register_blocking(self, eth_get_code)?;
            }

            RpcMethod::EthGetStorageAt => {
                module.register_blocking(self, eth_get_storage_at)?;
            }

            RpcMethod::EthSubscribe => {
                module.register_subscription(
                    RpcMethod::EthSubscribe.as_str(),
                    "eth_subscription",
                    RpcMethod::EthUnsubscribe.as_str(),
                    eth_subscribe,
                )?;
            }

            #[cfg(feature = "dev")]
            RpcMethod::EvmSetNextBlockTimestamp => {
                module.register_blocking(self, evm_set_next_block_timestamp)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::EvmMine => {
                module.register_blocking(self, evm_mine)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::HardhatReset => {
                module.register_blocking(self, stratus_reset)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusReset => {
                module.register_blocking(self, stratus_reset)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::HardhatSetStorageAt => {
                module.register_blocking(self, stratus_set_storage_at)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusSetStorageAt => {
                module.register_blocking(self, stratus_set_storage_at)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::HardhatSetNonce => {
                module.register_blocking(self, stratus_set_nonce)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusSetNonce => {
                module.register_blocking(self, stratus_set_nonce)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::HardhatSetBalance => {
                module.register_blocking(self, stratus_set_balance)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusSetBalance => {
                module.register_blocking(self, stratus_set_balance)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::HardhatSetCode => {
                module.register_blocking(self, stratus_set_code)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusSetCode => {
                module.register_blocking(self, stratus_set_code)?;
            }
            #[cfg(feature = "dev")]
            RpcMethod::StratusClearCache => {
                module.register_blocking(self, stratus_clear_cache)?;
            }
        }
        Ok(())
    }
}

/// jsonrpsee registration wrappers taking the wire name from [`RpcMethod`], so the registration
/// call sites and the enum cannot drift apart.
trait RpcModuleRegisterExt {
    /// Synchronous flavor, forwards to [`RpcModule::register_method`].
    fn register<R, F>(&mut self, method: RpcMethod, callback: F) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        F: Fn(Params, &RpcContext, &Extensions) -> R + Send + Sync + 'static;

    /// Blocking flavor, forwards to [`RpcModule::register_blocking_method`].
    fn register_blocking<R, F>(&mut self, method: RpcMethod, callback: F) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        F: Fn(Params, Arc<RpcContext>, Extensions) -> R + Clone + Send + Sync + 'static;

    /// Async flavor, forwards to [`RpcModule::register_async_method`].
    fn register_async<R, Fun, Fut>(&mut self, method: RpcMethod, callback: Fun) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        Fun: Fn(Params<'static>, Arc<RpcContext>, Extensions) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = R> + Send;
}

impl RpcModuleRegisterExt for RpcModule<RpcContext> {
    fn register<R, F>(&mut self, method: RpcMethod, callback: F) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        F: Fn(Params, &RpcContext, &Extensions) -> R + Send + Sync + 'static,
    {
        self.register_method(method.as_str(), callback)?;
        Ok(())
    }

    fn register_blocking<R, F>(&mut self, method: RpcMethod, callback: F) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        F: Fn(Params, Arc<RpcContext>, Extensions) -> R + Clone + Send + Sync + 'static,
    {
        self.register_blocking_method(method.as_str(), callback)?;
        Ok(())
    }

    fn register_async<R, Fun, Fut>(&mut self, method: RpcMethod, callback: Fun) -> anyhow::Result<()>
    where
        R: IntoResponse + 'static,
        Fun: Fn(Params<'static>, Arc<RpcContext>, Extensions) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = R> + Send,
    {
        self.register_async_method(method.as_str(), callback)?;
        Ok(())
    }
}

/// Coerces `&RpcMethod` into `&str` carrying the wire name, so callers pass the enum where a `&str` is expected.
impl Deref for RpcMethod {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

// -----------------------------------------------------------------------------
// Tests
// -----------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use strum::IntoEnumIterator;

    use super::RpcMethod;

    /// Every variant parses back from its own wire name, and no wire name fell back to the
    /// variant identifier, which would mean a missing `#[strum(serialize)]` attribute.
    #[test]
    fn rpc_method_wire_names_round_trip() {
        for method in RpcMethod::iter() {
            let name = method.as_str();
            assert_ne!(name, format!("{method:?}"), "wire name fell back to the variant identifier");
            assert_eq!(name.parse::<RpcMethod>(), Ok(method), "wire name does not round-trip: {name}");
        }
    }
}
