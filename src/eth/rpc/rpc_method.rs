//! Single source of truth for every JSON-RPC method name exposed by the server.
//!
//! The serialized value of each variant is the exact wire name, so parsing a request method and
//! registering a handler can never drift apart: both are driven by this enum and guarded by the
//! `register_methods_matches_enum` test in `server.rs`. Each variant's `#[kind]` tag also
//! declares how the method is registered and which handler fn serves it.

use std::future::Future;
use std::ops::Deref;
use std::sync::Arc;

use jsonrpsee::Extensions;
use jsonrpsee::IntoResponse;
use jsonrpsee::server::RpcModule;
use jsonrpsee::types::Params;
use stratus_macros::HasRegistrationKind;
use stratus_macros::RegistrationKind;
use strum::Display;
use strum::EnumIter;
use strum::EnumString;
use strum::IntoStaticStr;

use crate::eth::rpc::RpcContext;
use crate::eth::rpc::server::debug_trace_transaction;
use crate::eth::rpc::server::eth_accounts;
use crate::eth::rpc::server::eth_block_number_dispatch;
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
use crate::eth::rpc::server::stratus_get_block_and_receipts_dispatch;
use crate::eth::rpc::server::stratus_get_block_by_timestamp;
use crate::eth::rpc::server::stratus_get_block_with_changes_dispatch;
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
/// Registration loops over all variants of this enum ([`RpcMethod::register`]) and the derive
/// enforces a `#[kind]` tag for each one, so a new variant cannot be introduced without being
/// registered (or explicitly marked as a skip). The wire name, the registration kind, and the
/// handler fn are declared once, on the variant.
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
    #[kind(RegistrationKind::async_handler(stratus_health))]
    StratusHealth,
    // dev mode methods
    #[cfg(feature = "dev")]
    #[strum(serialize = "evm_setNextBlockTimestamp")]
    #[kind(RegistrationKind::blocking_handler(evm_set_next_block_timestamp))]
    EvmSetNextBlockTimestamp,
    #[cfg(feature = "dev")]
    #[strum(serialize = "evm_mine")]
    #[kind(RegistrationKind::blocking_handler(evm_mine))]
    EvmMine,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_reset")]
    #[kind(RegistrationKind::blocking_handler(stratus_reset))]
    HardhatReset,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_reset")]
    #[kind(RegistrationKind::blocking_handler(stratus_reset))]
    StratusReset,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setStorageAt")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_storage_at))]
    HardhatSetStorageAt,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setStorageAt")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_storage_at))]
    StratusSetStorageAt,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setNonce")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_nonce))]
    HardhatSetNonce,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setNonce")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_nonce))]
    StratusSetNonce,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setBalance")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_balance))]
    HardhatSetBalance,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setBalance")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_balance))]
    StratusSetBalance,
    #[cfg(feature = "dev")]
    #[strum(serialize = "hardhat_setCode")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_code))]
    HardhatSetCode,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_setCode")]
    #[kind(RegistrationKind::blocking_handler(stratus_set_code))]
    StratusSetCode,
    #[cfg(feature = "dev")]
    #[strum(serialize = "stratus_clearCache")]
    #[kind(RegistrationKind::blocking_handler(stratus_clear_cache))]
    StratusClearCache,
    // stratus admin
    #[strum(serialize = "stratus_enableTransactions")]
    #[kind(RegistrationKind::sync_handler(stratus_enable_transactions))]
    StratusEnableTransactions,
    #[strum(serialize = "stratus_disableTransactions")]
    #[kind(RegistrationKind::sync_handler(stratus_disable_transactions))]
    StratusDisableTransactions,
    #[strum(serialize = "stratus_enableMiner")]
    #[kind(RegistrationKind::sync_handler(stratus_enable_miner))]
    StratusEnableMiner,
    #[strum(serialize = "stratus_disableMiner")]
    #[kind(RegistrationKind::blocking_handler(stratus_disable_miner))]
    StratusDisableMiner,
    #[strum(serialize = "stratus_enableUnknownClients")]
    #[kind(RegistrationKind::sync_handler(stratus_enable_unknown_clients))]
    StratusEnableUnknownClients,
    #[strum(serialize = "stratus_disableUnknownClients")]
    #[kind(RegistrationKind::sync_handler(stratus_disable_unknown_clients))]
    StratusDisableUnknownClients,
    #[strum(serialize = "stratus_blockClient")]
    #[kind(RegistrationKind::sync_handler(stratus_block_client))]
    StratusBlockClient,
    #[strum(serialize = "stratus_unblockClient")]
    #[kind(RegistrationKind::sync_handler(stratus_unblock_client))]
    StratusUnblockClient,
    #[strum(serialize = "stratus_clearBlockedClients")]
    #[kind(RegistrationKind::sync_handler(stratus_clear_blocked_clients))]
    StratusClearBlockedClients,
    #[strum(serialize = "stratus_enableRestartOnUnhealthy")]
    #[kind(RegistrationKind::sync_handler(stratus_enable_restart_on_unhealthy))]
    StratusEnableRestartOnUnhealthy,
    #[strum(serialize = "stratus_disableRestartOnUnhealthy")]
    #[kind(RegistrationKind::sync_handler(stratus_disable_restart_on_unhealthy))]
    StratusDisableRestartOnUnhealthy,
    #[strum(serialize = "stratus_changeToLeader")]
    #[kind(RegistrationKind::async_handler(stratus_change_to_leader))]
    StratusChangeToLeader,
    #[strum(serialize = "stratus_changeToFollower")]
    #[kind(RegistrationKind::async_handler(stratus_change_to_follower))]
    StratusChangeToFollower,
    #[strum(serialize = "stratus_initImporter")]
    #[kind(RegistrationKind::async_handler(stratus_init_importer))]
    StratusInitImporter,
    #[strum(serialize = "stratus_shutdownImporter")]
    #[kind(RegistrationKind::async_handler(stratus_shutdown_importer))]
    StratusShutdownImporter,
    #[strum(serialize = "stratus_changeMinerMode")]
    #[kind(RegistrationKind::async_handler(stratus_change_miner_mode))]
    StratusChangeMinerMode,
    #[strum(serialize = "stratus_emitBlockEvents")]
    #[kind(RegistrationKind::async_handler(stratus_emit_block_events))]
    StratusEmitBlockEvents,
    // stratus state
    #[strum(serialize = "stratus_version")]
    #[kind(RegistrationKind::sync_handler(stratus_version))]
    StratusVersion,
    #[strum(serialize = "stratus_config")]
    #[kind(RegistrationKind::sync_handler(stratus_config))]
    StratusConfig,
    #[strum(serialize = "stratus_state")]
    #[kind(RegistrationKind::sync_handler(stratus_state))]
    StratusState,
    #[strum(serialize = "stratus_getSubscriptions")]
    #[kind(RegistrationKind::async_handler(stratus_get_subscriptions))]
    StratusGetSubscriptions,
    #[strum(serialize = "stratus_pendingTransactionsCount")]
    #[kind(RegistrationKind::sync_handler(stratus_pending_transactions_count))]
    StratusPendingTransactionsCount,
    // blockchain
    #[strum(serialize = "net_version")]
    #[kind(RegistrationKind::sync_handler(net_version))]
    NetVersion,
    #[strum(serialize = "net_listening")]
    #[kind(RegistrationKind::async_handler(net_listening))]
    NetListening,
    #[strum(serialize = "eth_chainId")]
    #[kind(RegistrationKind::sync_handler(eth_chain_id))]
    EthChainId,
    #[strum(serialize = "web3_clientVersion")]
    #[kind(RegistrationKind::sync_handler(web3_client_version))]
    Web3ClientVersion,
    // gas
    #[strum(serialize = "eth_gasPrice")]
    #[kind(RegistrationKind::sync_handler(eth_gas_price))]
    EthGasPrice,
    // stratus importing helpers
    // dispatched to the dedicated exporter runtime, so importer requests cannot stall behind a
    // saturated main blocking pool (which makes followers fall behind)
    #[strum(serialize = "stratus_getBlockAndReceipts")]
    #[kind(RegistrationKind::async_handler(stratus_get_block_and_receipts_dispatch))]
    StratusGetBlockAndReceipts,
    #[strum(serialize = "stratus_getBlockWithChanges")]
    #[kind(RegistrationKind::async_handler(stratus_get_block_with_changes_dispatch))]
    StratusGetBlockWithChanges,
    // block
    // `eth_blockNumber` is on the follower sync critical path (polled every sync interval), so it
    // is also dispatched to the dedicated exporter runtime
    #[strum(serialize = "eth_blockNumber")]
    #[kind(RegistrationKind::async_handler(eth_block_number_dispatch))]
    EthBlockNumber,
    #[strum(serialize = "eth_getBlockByNumber")]
    #[kind(RegistrationKind::blocking_handler(eth_get_block_by_number))]
    EthGetBlockByNumber,
    #[strum(serialize = "eth_getBlockByHash")]
    #[kind(RegistrationKind::blocking_handler(eth_get_block_by_hash))]
    EthGetBlockByHash,
    #[strum(serialize = "stratus_getBlockByTimestamp")]
    #[kind(RegistrationKind::blocking_handler(stratus_get_block_by_timestamp))]
    StratusGetBlockByTimestamp,
    #[strum(serialize = "eth_getUncleByBlockHashAndIndex")]
    #[kind(RegistrationKind::sync_handler(eth_get_uncle_by_block_hash_and_index))]
    EthGetUncleByBlockHashAndIndex,
    // transactions
    #[strum(serialize = "eth_getTransactionByHash")]
    #[kind(RegistrationKind::blocking_handler(eth_get_transaction_by_hash))]
    EthGetTransactionByHash,
    #[strum(serialize = "eth_getTransactionReceipt")]
    #[kind(RegistrationKind::blocking_handler(eth_get_transaction_receipt))]
    EthGetTransactionReceipt,
    #[strum(serialize = "eth_estimateGas")]
    #[kind(RegistrationKind::blocking_handler(eth_estimate_gas))]
    EthEstimateGas,
    #[strum(serialize = "eth_call")]
    #[kind(RegistrationKind::blocking_handler(eth_call))]
    EthCall,
    #[strum(serialize = "stratus_call")]
    #[kind(RegistrationKind::blocking_handler(stratus_call))]
    StratusCall,
    #[strum(serialize = "stratus_accessList")]
    #[kind(RegistrationKind::blocking_handler(stratus_access_list))]
    StratusAccessList,
    #[strum(serialize = "stratus_getTransactionResult")]
    #[kind(RegistrationKind::blocking_handler(stratus_get_transaction_result))]
    StratusGetTransactionResult,
    #[strum(serialize = "debug_traceTransaction")]
    #[kind(RegistrationKind::blocking_handler(debug_trace_transaction))]
    DebugTraceTransaction,

    // logs
    #[strum(serialize = "eth_getLogs")]
    #[kind(RegistrationKind::blocking_handler(eth_get_logs))]
    EthGetLogs,

    // account
    #[strum(serialize = "eth_accounts")]
    #[kind(RegistrationKind::sync_handler(eth_accounts))]
    EthAccounts,
    #[strum(serialize = "eth_getTransactionCount")]
    #[kind(RegistrationKind::blocking_handler(eth_get_transaction_count))]
    EthGetTransactionCount,
    #[strum(serialize = "eth_getBalance")]
    #[kind(RegistrationKind::blocking_handler(eth_get_balance))]
    EthGetBalance,
    #[strum(serialize = "eth_getCode")]
    #[kind(RegistrationKind::blocking_handler(eth_get_code))]
    EthGetCode,

    // storage
    #[strum(serialize = "eth_getStorageAt")]
    #[kind(RegistrationKind::blocking_handler(eth_get_storage_at))]
    EthGetStorageAt,

    // subscriptions
    #[strum(serialize = "eth_subscribe")]
    #[kind(RegistrationKind::Subscription)]
    EthSubscribe,
    #[strum(serialize = "eth_unsubscribe")]
    #[kind(RegistrationKind::Subscription)]
    EthUnsubscribe,
}

/// Runs the jsonrpsee registration call for the concrete handler fn captured in the tag.
pub type HandlerRegistration = Box<dyn Fn(&mut RpcModule<RpcContext>, RpcMethod) -> anyhow::Result<()> + Send + Sync + 'static>;

/// How a method is served and registered on the jsonrpsee module.
///
/// Each [`RpcMethod`] variant declares one of these in its `#[kind]` tag, and the tag carries
/// the handler fn alongside it, so the registration flavor and the handler live in a single
/// place.
pub enum RegistrationKind {
    /// Served inline on the async runtime through [`RpcModule::register_method`].
    Sync(HandlerRegistration),
    /// Served as an async future through [`RpcModule::register_async_method`].
    Async(HandlerRegistration),
    /// Served on the dedicated blocking pool through [`RpcModule::register_blocking_method`].
    Blocking(HandlerRegistration),
    /// Intercepted by the RPC middleware and dispatched to the dedicated blocking pool, so it
    /// is never registered on the module.
    Middleware,
    /// Registered as a jsonrpsee subscription pair instead of a plain method.
    Subscription,
}

impl RegistrationKind {
    /// Registers `handler` as a synchronous method.
    pub fn sync_handler<R, F>(handler: F) -> Self
    where
        R: IntoResponse + 'static,
        F: Fn(Params, &RpcContext, &Extensions) -> R + Copy + Send + Sync + 'static,
    {
        Self::Sync(Box::new(move |module, method| module.register(method, handler)))
    }

    /// Registers `handler` as an async method.
    pub fn async_handler<R, Fun, Fut>(handler: Fun) -> Self
    where
        R: IntoResponse + 'static,
        Fun: Fn(Params<'static>, Arc<RpcContext>, Extensions) -> Fut + Copy + Send + Sync + 'static,
        Fut: Future<Output = R> + Send,
    {
        Self::Async(Box::new(move |module, method| module.register_async(method, handler)))
    }

    /// Registers `handler` as a blocking method.
    pub fn blocking_handler<R, F>(handler: F) -> Self
    where
        R: IntoResponse + 'static,
        F: Fn(Params, Arc<RpcContext>, Extensions) -> R + Copy + Send + Sync + 'static,
    {
        Self::Blocking(Box::new(move |module, method| module.register_blocking(method, handler)))
    }
}

impl std::fmt::Debug for RegistrationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let name = match self {
            Self::Sync(_) => "Sync",
            Self::Async(_) => "Async",
            Self::Blocking(_) => "Blocking",
            Self::Middleware => "Middleware",
            Self::Subscription => "Subscription",
        };
        f.write_str(name)
    }
}

impl RpcMethod {
    /// Exact JSON-RPC wire name of the method.
    pub fn as_str(self) -> &'static str {
        self.into()
    }

    /// Registers this method's handler on the module, dispatching to the jsonrpsee flavor its
    /// [`RegistrationKind`] declares.
    ///
    /// The subscription pair is pinned by name because `eth_subscribe` also registers
    /// `eth_unsubscribe` as a side effect, and any other variant tagged as a subscription is
    /// rejected. The middleware-intercepted transaction submission pair is a no-op: the
    /// middleware dispatches it instead of the module.
    pub fn register(self, module: &mut RpcModule<RpcContext>) -> anyhow::Result<()> {
        match self {
            RpcMethod::EthSubscribe => {
                module.register_subscription(
                    RpcMethod::EthSubscribe.as_str(),
                    "eth_subscription",
                    RpcMethod::EthUnsubscribe.as_str(),
                    eth_subscribe,
                )?;
            }
            RpcMethod::EthUnsubscribe => {}
            method => match method.registration_kind() {
                RegistrationKind::Sync(handler) | RegistrationKind::Async(handler) | RegistrationKind::Blocking(handler) => handler(module, method)?,
                RegistrationKind::Middleware => {}
                RegistrationKind::Subscription => {
                    anyhow::bail!("subscription method must be pinned in `register`: {}", method.as_str())
                }
            },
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
