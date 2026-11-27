//! RPC server for HTTP and WS.

use std::collections::HashMap;
use std::future::Future;
use std::ops::Deref;
use std::str::FromStr;
use std::sync::Arc;
use std::sync::LazyLock;
use std::time::Duration;

use alloy_primitives::U256;
use alloy_rpc_types_trace::geth::GethDebugTracingOptions;
use alloy_rpc_types_trace::geth::GethTrace;
use anyhow::Result;
use futures::FutureExt;
use futures::future::BoxFuture;
use futures::join;
use http::Method;
use itertools::Itertools;
use jsonrpsee::Extensions;
use jsonrpsee::IntoResponse;
use jsonrpsee::IntoSubscriptionCloseResponse;
use jsonrpsee::MethodResponse;
use jsonrpsee::PendingSubscriptionSink;
use jsonrpsee::server::BatchRequestConfig;
use jsonrpsee::server::RandomStringIdProvider;
use jsonrpsee::server::RpcModule;
use jsonrpsee::server::Server as RpcServer;
use jsonrpsee::server::ServerConfig;
use jsonrpsee::server::ServerHandle;
use jsonrpsee::server::middleware::http::ProxyGetRequestLayer;
use jsonrpsee::types::Id;
use jsonrpsee::types::Params;
use jsonrpsee::types::Request;
use jsonrpsee::ws_client::RpcServiceBuilder;
use parking_lot::RwLock;
use serde_json::json;
use serde_json::value::RawValue;
use serde_json::value::to_raw_value;
use stratus_metrics as metrics;
use strum::IntoEnumIterator;
use tokio::runtime::Handle;
use tokio::select;
use tokio::sync::Semaphore;
use tokio::sync::SemaphorePermit;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tower_http::cors::Any;
use tower_http::cors::CorsLayer;
use tracing::Instrument;
use tracing::Span;
use tracing::field;
use tracing::info_span;

use crate::GlobalState;
use crate::NodeMode;
use crate::alias::AlloyReceipt;
use crate::alias::JsonValue;
use crate::config::StratusConfig;
use crate::eth::codegen;
use crate::eth::codegen::CONTRACTS;
use crate::eth::executor::AccessListOutput;
use crate::eth::executor::CallExecutionOutput;
use crate::eth::executor::Executor;
use crate::eth::executor::ExecutorError;
use crate::eth::follower::ConsensusError;
use crate::eth::follower::ImporterError;
use crate::eth::follower::consensus::Consensus;
use crate::eth::follower::importer::ImporterConfig;
use crate::eth::follower::importer::ImporterConsensus;
use crate::eth::follower::importer::ImporterRuntime;
use crate::eth::follower::importer::send_block_to_kafka;
use crate::eth::miner::Miner;
use crate::eth::miner::MinerMode;
use crate::eth::rpc::BlockFilter;
use crate::eth::rpc::LogFilterInput;
use crate::eth::rpc::RpcContext;
use crate::eth::rpc::RpcError;
use crate::eth::rpc::RpcHttpMiddleware;
use crate::eth::rpc::RpcMethod;
use crate::eth::rpc::RpcMiddleware;
use crate::eth::rpc::RpcServerConfig;
use crate::eth::rpc::RpcSubscriptions;
use crate::eth::rpc::exporter::ExporterRuntime;
use crate::eth::rpc::middleware::TransactionTracingIdentifiers;
use crate::eth::rpc::middleware::decode_input_arguments;
use crate::eth::rpc::next_rpc_param;
use crate::eth::rpc::next_rpc_param_or_default;
use crate::eth::rpc::pagination;
use crate::eth::rpc::pagination::ResponseFormat;
use crate::eth::rpc::parser::RpcExtensionsExt;
use crate::eth::rpc::parser::parse_rpc_rlp;
use crate::eth::rpc::subscriptions::RpcSubscriptionsHandles;
use crate::eth::storage::StorageError;
use crate::eth::storage::StratusStorage;
use crate::eth::types::Address;
use crate::eth::types::Bytes;
use crate::eth::types::CallInput;
use crate::eth::types::ChainId;
use crate::eth::types::DecodeInputError;
use crate::eth::types::Hash;
#[cfg(feature = "dev")]
use crate::eth::types::Nonce;
use crate::eth::types::SlotIndex;
#[cfg(feature = "dev")]
use crate::eth::types::SlotValue;
use crate::eth::types::StateError;
use crate::eth::types::StratusError;
use crate::eth::types::TargetState;
use crate::eth::types::TransactionInput;
use crate::eth::types::TransactionStage;
use crate::eth::types::UnexpectedError;
#[cfg(feature = "dev")]
use crate::eth::types::Wei;
use crate::ext::InfallibleExt;
use crate::ext::WatchReceiverExt;
use crate::ext::not;
use crate::ext::parse_duration;
use crate::ext::spawn;
use crate::ext::to_json_string;
use crate::ext::to_json_value;
use crate::infra::build_info;
use crate::infra::kafka::KafkaConfig;
use crate::infra::tracing::SpanExt;
use crate::log_and_err;
// -----------------------------------------------------------------------------
// Server
// -----------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
#[derive(Clone, derive_new::new)]
pub struct Server {
    // services
    pub storage: Arc<StratusStorage>,
    pub executor: Arc<Executor>,
    pub miner: Arc<Miner>,
    pub importer: Arc<RwLock<Option<Arc<ImporterConsensus>>>>,
    pub importer_runtime: Arc<RwLock<Option<ImporterRuntime>>>,
    pub exporter_runtime: Arc<RwLock<Option<ExporterRuntime>>>,

    // config
    pub app_config: StratusConfig,
    pub rpc_config: RpcServerConfig,
    pub chain_id: ChainId,
}

/// Running JSON-RPC server, stopped by [`Self::shutdown`].
pub struct RpcServerHandle {
    shutdown: CancellationToken,
    serve_task: JoinHandle<()>,
    health_worker: JoinHandle<()>,
}

impl RpcServerHandle {
    /// Stops accepting requests and waits up to `rpc.shutdown_timeout` for the in-flight ones to finish.
    pub async fn shutdown(self) {
        tracing::info!("shutting down rpc server");
        self.shutdown.cancel();
        if let Err(e) = self.serve_task.await {
            tracing::error!(reason = ?e, "rpc server task failed");
        }
        if let Err(e) = self.health_worker.await {
            tracing::error!(reason = ?e, "health worker task failed");
        }
        tracing::info!("rpc server shut down");
    }
}

impl Server {
    /// Starts serving JSON-RPC requests, restarting the server whenever it becomes unhealthy.
    pub async fn start(self: &Arc<Self>) -> Result<RpcServerHandle> {
        self.update_health().await;
        let (server, subscriptions) = self._serve().await?;

        let shutdown = CancellationToken::new();
        let health_worker = spawn("rpc::health-worker", Arc::clone(self).health_worker(shutdown.clone()));
        let serve_task = spawn("rpc-server", Arc::clone(self).serve(server, subscriptions, shutdown.clone()));
        Ok(RpcServerHandle {
            shutdown,
            serve_task,
            health_worker,
        })
    }

    /// Serves requests until `shutdown` is cancelled, then stops accepting requests and waits up to
    /// `rpc.shutdown_timeout` for the in-flight ones to finish.
    async fn serve(self: Arc<Self>, mut server: ServerHandle, mut subscriptions: RpcSubscriptionsHandles, shutdown: CancellationToken) {
        const TASK_NAME: &str = "rpc-server";
        let mut health = GlobalState::get_health_receiver();
        health.mark_unchanged();

        loop {
            select! {
                _ = shutdown.cancelled() => break,
                _ = server.clone().stopped() => {
                    GlobalState::shutdown_from(TASK_NAME, "finished unexpectedly");
                    break;
                },
                // If the health state changes to unhealthy, recreate the server and subscriptions, dropping all connections
                _ = health.wait_for_change(|healthy| GlobalState::restart_on_unhealthy() && !healthy) => {
                    tracing::info!("health state changed to unhealthy, restarting the rpc server");
                    metrics::inc_rpc_server_restarts();
                    let _ = server.stop();
                    subscriptions.abort();
                    join!(server.clone().stopped(), subscriptions.stopped());
                    match self._serve().await {
                        Ok(restarted) => (server, subscriptions) = restarted,
                        Err(e) => {
                            tracing::error!(reason = ?e, "failed to restart rpc server");
                            GlobalState::shutdown_from(TASK_NAME, "failed to restart");
                            return;
                        }
                    }
                }
            }
        }

        let timeout = self.rpc_config.rpc_shutdown_timeout;
        let _ = server.stop();
        if tokio::time::timeout(timeout, server.stopped()).await.is_err() {
            tracing::error!(?timeout, "timed out waiting for in-flight rpc requests to finish");
        }
        subscriptions.abort();
        subscriptions.stopped().await;
    }

    /// Shuts down the exporter runtime.
    pub async fn shutdown_exporter(&self) {
        tracing::info!("shutting down exporter");
        if let Some(exporter_runtime) = self.take_exporter_runtime()
            && let Err(e) = exporter_runtime.shutdown().await
        {
            tracing::error!(reason = ?e, "failed to shutdown exporter runtime");
        }
        tracing::info!("exporter shut down");
    }

    /// Shuts down the importer runtime.
    pub async fn shutdown_importer(&self) {
        tracing::info!("shutting down importer");
        if let Some(importer_runtime) = self.take_importer_runtime()
            && let Err(e) = importer_runtime.shutdown().await
        {
            tracing::error!(reason = ?e, "failed to shutdown importer runtime");
        }
        tracing::info!("importer shut down");
    }

    /// Starts JSON-RPC server.
    async fn _serve(&self) -> anyhow::Result<(ServerHandle, RpcSubscriptionsHandles)> {
        let this = self.clone();
        const TASK_NAME: &str = "rpc-server";
        tracing::info!(%this.rpc_config.rpc_address, %this.rpc_config.rpc_max_connections, "creating {}", TASK_NAME);

        // configure subscriptions
        let subs = RpcSubscriptions::spawn(
            this.miner.notifier_pending_txs.subscribe(),
            this.miner.notifier_blocks.subscribe(),
            this.miner.notifier_logs.subscribe(),
        );

        // configure context
        let ctx = Arc::new(RpcContext {
            server: Arc::new(this.clone()),
            client_version: "stratus",
            subs: Arc::clone(&subs.connected),
        });

        // configure module
        let mut module = RpcModule::<RpcContext>::from_arc(Arc::clone(&ctx));
        module = register_methods(module)?;

        // configure middleware
        let cors = CorsLayer::new().allow_methods([Method::POST]).allow_origin(Any).allow_headers(Any);
        let rpc_middleware = RpcServiceBuilder::new().layer_fn(move |service| RpcMiddleware::new(service, Arc::clone(&ctx)));
        let http_middleware = tower::ServiceBuilder::new().layer(cors).layer_fn(RpcHttpMiddleware::new).layer(
            ProxyGetRequestLayer::new([
                ("/health", RpcMethod::StratusHealth.as_str()),
                ("/version", RpcMethod::StratusVersion.as_str()),
                ("/config", RpcMethod::StratusConfig.as_str()),
                ("/state", RpcMethod::StratusState.as_str()),
            ])
            .unwrap(),
        );

        let server_config = ServerConfig::builder()
            .set_id_provider(RandomStringIdProvider::new(8))
            .max_connections(this.rpc_config.rpc_max_connections)
            .max_response_body_size(this.rpc_config.rpc_max_response_size_bytes)
            .set_batch_request_config(BatchRequestConfig::Limit(this.rpc_config.batch_request_limit))
            .build();

        // serve module
        let server = RpcServer::builder()
            .set_rpc_middleware(rpc_middleware)
            .set_http_middleware(http_middleware)
            .set_config(server_config)
            .build(this.rpc_config.rpc_address)
            .await?;

        let handle_rpc_server = server.start(module);
        Ok((handle_rpc_server, subs.handles))
    }

    /// Updates the health status at the configured interval until `shutdown` is cancelled.
    async fn health_worker(self: Arc<Self>, shutdown: CancellationToken) {
        let mut interval = tokio::time::interval(Duration::from_millis(self.rpc_config.health_check_interval_ms));
        loop {
            select! {
                _ = interval.tick() => self.update_health().await,
                _ = shutdown.cancelled() => return,
            }
        }
    }

    async fn update_health(&self) {
        let is_healthy = self.health().await;
        GlobalState::set_health(is_healthy);
        metrics::set_consensus_is_ready(if is_healthy { 1u64 } else { 0u64 });
    }

    fn read_importer(&self) -> Option<Arc<ImporterConsensus>> {
        self.importer.read().as_ref().map(Arc::clone)
    }

    pub fn set_importer(&self, importer: Option<Arc<ImporterConsensus>>) {
        *self.importer.write() = importer;
    }

    pub fn set_importer_runtime(&self, importer_runtime: Option<ImporterRuntime>) {
        *self.importer_runtime.write() = importer_runtime;
    }

    fn take_importer_runtime(&self) -> Option<ImporterRuntime> {
        self.importer_runtime.write().take()
    }

    fn take_exporter_runtime(&self) -> Option<ExporterRuntime> {
        self.exporter_runtime.write().take()
    }

    /// Handle of the dedicated exporter runtime for dispatching importer-facing requests.
    fn exporter_handle(&self) -> Option<Handle> {
        self.exporter_runtime.read().as_ref().map(|runtime| runtime.handle().clone())
    }

    async fn health(&self) -> bool {
        match GlobalState::get_node_mode() {
            NodeMode::Leader | NodeMode::FakeLeader => true,
            NodeMode::Follower =>
                if GlobalState::is_importer_shutdown() {
                    tracing::warn!("stratus is unhealthy because importer is shutdown");
                    false
                } else {
                    match self.read_importer() {
                        Some(importer) => importer.should_serve().await,
                        None => {
                            tracing::warn!("stratus is unhealthy because importer is not available");
                            false
                        }
                    }
                },
        }
    }
}

fn register_methods(mut module: RpcModule<RpcContext>) -> anyhow::Result<RpcModule<RpcContext>> {
    for method in RpcMethod::iter() {
        register_method(&mut module, method)?;
    }
    Ok(module)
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

/// Registers a single method on the module, dispatching to the jsonrpsee flavor it requires.
///
/// The exhaustive match guarantees every [`RpcMethod`] variant is either registered here or
/// explicitly skipped: the middleware-intercepted transaction submission pair is a no-op (see
/// [`RpcMethod::is_module_registered`]) and `eth_unsubscribe` is registered as a side effect of
/// the `eth_subscribe` subscription.
fn register_method(module: &mut RpcModule<RpcContext>, method: RpcMethod) -> anyhow::Result<()> {
    match method {
        RpcMethod::EthSendRawTransaction | RpcMethod::StratusSendRawTransactionAndGetReceipt => {}
        RpcMethod::EthUnsubscribe => {}

        RpcMethod::StratusHealth => {
            module.register_async(method, stratus_health)?;
        }

        RpcMethod::StratusEnableTransactions => {
            module.register(method, stratus_enable_transactions)?;
        }
        RpcMethod::StratusDisableTransactions => {
            module.register(method, stratus_disable_transactions)?;
        }
        RpcMethod::StratusEnableMiner => {
            module.register(method, stratus_enable_miner)?;
        }
        RpcMethod::StratusDisableMiner => {
            module.register_blocking(method, stratus_disable_miner)?;
        }
        RpcMethod::StratusEnableUnknownClients => {
            module.register(method, stratus_enable_unknown_clients)?;
        }
        RpcMethod::StratusDisableUnknownClients => {
            module.register(method, stratus_disable_unknown_clients)?;
        }
        RpcMethod::StratusBlockClient => {
            module.register(method, stratus_block_client)?;
        }
        RpcMethod::StratusUnblockClient => {
            module.register(method, stratus_unblock_client)?;
        }
        RpcMethod::StratusClearBlockedClients => {
            module.register(method, stratus_clear_blocked_clients)?;
        }
        RpcMethod::StratusEnableRestartOnUnhealthy => {
            module.register(method, stratus_enable_restart_on_unhealthy)?;
        }
        RpcMethod::StratusDisableRestartOnUnhealthy => {
            module.register(method, stratus_disable_restart_on_unhealthy)?;
        }
        RpcMethod::StratusChangeToLeader => {
            module.register_async(method, stratus_change_to_leader)?;
        }
        RpcMethod::StratusChangeToFollower => {
            module.register_async(method, stratus_change_to_follower)?;
        }
        RpcMethod::StratusInitImporter => {
            module.register_async(method, stratus_init_importer)?;
        }
        RpcMethod::StratusShutdownImporter => {
            module.register_async(method, stratus_shutdown_importer)?;
        }
        RpcMethod::StratusChangeMinerMode => {
            module.register_async(method, stratus_change_miner_mode)?;
        }
        RpcMethod::StratusEmitBlockEvents => {
            module.register_async(method, stratus_emit_block_events)?;
        }

        RpcMethod::StratusVersion => {
            module.register(method, stratus_version)?;
        }
        RpcMethod::StratusConfig => {
            module.register(method, stratus_config)?;
        }
        RpcMethod::StratusState => {
            module.register(method, stratus_state)?;
        }
        RpcMethod::StratusGetSubscriptions => {
            module.register_async(method, stratus_get_subscriptions)?;
        }
        RpcMethod::StratusPendingTransactionsCount => {
            module.register(method, stratus_pending_transactions_count)?;
        }

        RpcMethod::NetVersion => {
            module.register(method, net_version)?;
        }
        RpcMethod::NetListening => {
            module.register_async(method, net_listening)?;
        }
        RpcMethod::EthChainId => {
            module.register(method, eth_chain_id)?;
        }
        RpcMethod::Web3ClientVersion => {
            module.register(method, web3_client_version)?;
        }

        RpcMethod::EthGasPrice => {
            module.register(method, eth_gas_price)?;
        }

        RpcMethod::StratusGetBlockAndReceipts => {
            module.register_async(method, |params, ctx, ext| {
                dispatch_exporter_method(stratus_get_block_and_receipts, params, ctx, ext)
            })?;
        }
        RpcMethod::StratusGetBlockWithChanges => {
            module.register_async(method, |params, ctx, ext| {
                dispatch_exporter_method(stratus_get_block_with_changes, params, ctx, ext)
            })?;
        }
        RpcMethod::EthBlockNumber => {
            module.register_async(method, |params, ctx, ext| dispatch_exporter_method(eth_block_number, params, ctx, ext))?;
        }

        RpcMethod::EthGetBlockByNumber => {
            module.register_blocking(method, eth_get_block_by_number)?;
        }
        RpcMethod::EthGetBlockByHash => {
            module.register_blocking(method, eth_get_block_by_hash)?;
        }
        RpcMethod::StratusGetBlockByTimestamp => {
            module.register_blocking(method, stratus_get_block_by_timestamp)?;
        }
        RpcMethod::EthGetUncleByBlockHashAndIndex => {
            module.register(method, eth_get_uncle_by_block_hash_and_index)?;
        }

        RpcMethod::EthGetTransactionByHash => {
            module.register_blocking(method, eth_get_transaction_by_hash)?;
        }
        RpcMethod::EthGetTransactionReceipt => {
            module.register_blocking(method, eth_get_transaction_receipt)?;
        }
        RpcMethod::EthEstimateGas => {
            module.register_blocking(method, eth_estimate_gas)?;
        }
        RpcMethod::EthCall => {
            module.register_blocking(method, eth_call)?;
        }
        RpcMethod::StratusCall => {
            module.register_blocking(method, stratus_call)?;
        }
        RpcMethod::StratusAccessList => {
            module.register_blocking(method, stratus_access_list)?;
        }
        RpcMethod::StratusGetTransactionResult => {
            module.register_blocking(method, stratus_get_transaction_result)?;
        }
        RpcMethod::DebugTraceTransaction => {
            module.register_blocking(method, debug_trace_transaction)?;
        }

        RpcMethod::EthGetLogs => {
            module.register_blocking(method, eth_get_logs)?;
        }

        RpcMethod::EthAccounts => {
            module.register(method, eth_accounts)?;
        }
        RpcMethod::EthGetTransactionCount => {
            module.register_blocking(method, eth_get_transaction_count)?;
        }
        RpcMethod::EthGetBalance => {
            module.register_blocking(method, eth_get_balance)?;
        }
        RpcMethod::EthGetCode => {
            module.register_blocking(method, eth_get_code)?;
        }

        RpcMethod::EthGetStorageAt => {
            module.register_blocking(method, eth_get_storage_at)?;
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
            module.register_blocking(method, evm_set_next_block_timestamp)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::EvmMine => {
            module.register_blocking(method, evm_mine)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::HardhatReset => {
            module.register_blocking(method, stratus_reset)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusReset => {
            module.register_blocking(method, stratus_reset)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::HardhatSetStorageAt => {
            module.register_blocking(method, stratus_set_storage_at)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusSetStorageAt => {
            module.register_blocking(method, stratus_set_storage_at)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::HardhatSetNonce => {
            module.register_blocking(method, stratus_set_nonce)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusSetNonce => {
            module.register_blocking(method, stratus_set_nonce)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::HardhatSetBalance => {
            module.register_blocking(method, stratus_set_balance)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusSetBalance => {
            module.register_blocking(method, stratus_set_balance)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::HardhatSetCode => {
            module.register_blocking(method, stratus_set_code)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusSetCode => {
            module.register_blocking(method, stratus_set_code)?;
        }
        #[cfg(feature = "dev")]
        RpcMethod::StratusClearCache => {
            module.register_blocking(method, stratus_clear_cache)?;
        }
    }
    Ok(())
}

/// Dispatches an importer-facing blocking method onto the dedicated exporter runtime.
///
/// These methods are on the follower sync critical path: when the main blocking pool saturates with
/// external traffic (`eth_call`, `eth_getLogs`, ...), queued importer requests stall and followers
/// fall behind. The exporter runtime's dedicated blocking pool keeps them isolated. Falls back to
/// the main runtime's blocking pool when the exporter runtime is no longer available (shutdown).
async fn dispatch_exporter_method<T, F>(handler: F, params: Params<'static>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<T, StratusError>
where
    T: Send + 'static,
    F: FnOnce(Params<'static>, Arc<RpcContext>, Extensions) -> Result<T, StratusError> + Send + 'static,
{
    let response = match ctx.server.exporter_handle() {
        Some(handle) => handle.spawn_blocking(move || handler(params, ctx, ext)).await,
        None => tokio::task::spawn_blocking(move || handler(params, ctx, ext)).await,
    };
    response.unwrap_or_else(|error| {
        tracing::error!(reason = ?error, "exporter blocking method failed to join");
        Err(StratusError::Unexpected(UnexpectedError::Unexpected(anyhow::anyhow!(error))))
    })
}

// -----------------------------------------------------------------------------
// Debug
// -----------------------------------------------------------------------------

#[cfg(feature = "dev")]
fn evm_mine(_params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    ctx.server.miner.mine_local_and_commit()?;
    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn stratus_clear_cache(_params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    ctx.server.storage.clear_cache();
    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn evm_set_next_block_timestamp(params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    use crate::eth::types::UnixTime;
    use crate::log_and_err;

    let (_, timestamp) = next_rpc_param::<UnixTime>(params.sequence())?;
    let latest = ctx.server.storage.read_block(BlockFilter::Latest)?;
    match latest {
        Some(block) => UnixTime::set_offset(block.header.timestamp, timestamp)?,
        None => return log_and_err!("reading latest block returned None")?,
    }
    Ok(to_json_value(timestamp))
}

// -----------------------------------------------------------------------------
// Status - Health checks
// -----------------------------------------------------------------------------

#[allow(unused_variables)]
async fn stratus_health(_: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    #[cfg(feature = "dev")]
    ctx.server.update_health().await;

    if GlobalState::is_shutdown() {
        tracing::warn!("liveness check failed because of shutdown");
        return Err(StateError::StratusShutdown.into());
    }

    if GlobalState::is_healthy() {
        Ok(json!(true))
    } else {
        Err(StateError::StratusNotReady.into())
    }
}

// -----------------------------------------------------------------------------
// Stratus - Admin
// -----------------------------------------------------------------------------

#[cfg(feature = "dev")]
fn stratus_reset(_: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    // make the reset exclusive with transaction execution, mining and commit, otherwise a concurrent mine can
    // permanently desync the pending and mined block numbers
    let _mining_locks = ctx.server.miner.lock_state_for_reset();
    ctx.server.storage.reset_to_genesis()?;
    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn stratus_set_storage_at(params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (params, index) = next_rpc_param::<SlotIndex>(params)?;
    let (_, value) = next_rpc_param::<SlotValue>(params)?;

    tracing::info!(%address, %index, %value, "setting storage at address and index");

    ctx.server.storage.set_storage_at(address, index, value)?;

    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn stratus_set_nonce(params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, nonce) = next_rpc_param::<Nonce>(params)?;

    tracing::info!(%address, %nonce, "setting nonce for address");

    ctx.server.storage.set_nonce(address, nonce)?;

    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn stratus_set_balance(params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, balance) = next_rpc_param::<Wei>(params)?;

    tracing::info!(%address, %balance, "setting balance for address");

    ctx.server.storage.set_balance(address, balance)?;

    Ok(to_json_value(true))
}

#[cfg(feature = "dev")]
fn stratus_set_code(params: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, code) = next_rpc_param::<Bytes>(params)?;

    tracing::info!(%address, code_size = %code.0.len(), "setting code for address");

    ctx.server.storage.set_code(address, code)?;

    Ok(to_json_value(true))
}

static MODE_CHANGE_SEMAPHORE: LazyLock<Semaphore> = LazyLock::new(|| Semaphore::new(1));

async fn stratus_change_to_leader(_: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    ext.authentication().auth_admin()?;
    let permit = MODE_CHANGE_SEMAPHORE.try_acquire();
    let _permit: SemaphorePermit = match permit {
        Ok(permit) => permit,
        Err(_) => return Err(StateError::ModeChangeInProgress.into()),
    };

    const LEADER_MINER_INTERVAL: Duration = Duration::from_secs(1);
    tracing::info!("starting process to change node to leader");

    if GlobalState::get_node_mode() == NodeMode::Leader {
        tracing::info!("node is already in leader mode, no changes made");
        return Ok(json!(false));
    }

    if GlobalState::is_transactions_enabled() {
        tracing::error!("transactions are currently enabled, cannot change node mode");
        return Err(StateError::TransactionsEnabled.into());
    }

    tracing::info!("shutting down importer");
    let shutdown_importer_result = stratus_shutdown_importer(Params::new(None), Arc::clone(&ctx), ext.clone()).await;
    match shutdown_importer_result {
        Ok(_) => tracing::info!("importer shutdown successfully"),
        Err(StratusError::Importer(ImporterError::AlreadyShutdown)) => {
            tracing::warn!("importer is already shutdown, continuing");
        }
        Err(e) => {
            tracing::error!(reason = ?e, "failed to shutdown importer");
            return Err(e);
        }
    }

    tracing::info!("wait for importer to shutdown");
    GlobalState::wait_for_importer_to_finish().await;

    let change_miner_mode_result = change_miner_mode(MinerMode::Interval(LEADER_MINER_INTERVAL), &ctx).await;
    if let Err(e) = change_miner_mode_result {
        tracing::error!(reason = ?e, "failed to change miner mode");
        return Err(e);
    }
    tracing::info!("miner mode changed to interval(1s) successfully");

    GlobalState::set_node_mode(NodeMode::Leader);
    ctx.server.storage.clear_cache();
    tracing::info!("node mode changed to leader successfully, cache cleared");

    Ok(json!(true))
}

async fn stratus_change_to_follower(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    ext.authentication().auth_admin()?;
    let permit = MODE_CHANGE_SEMAPHORE.try_acquire();
    let _permit: SemaphorePermit = match permit {
        Ok(permit) => permit,
        Err(_) => return Err(StateError::ModeChangeInProgress.into()),
    };

    tracing::info!("starting process to change node to follower");

    if GlobalState::get_node_mode() == NodeMode::Follower {
        tracing::info!("node is already in follower mode, no changes made");
        return Ok(json!(false));
    }

    if GlobalState::is_transactions_enabled() {
        tracing::error!("transactions are currently enabled, cannot change node mode");
        return Err(StateError::TransactionsEnabled.into());
    }

    let pending_txs = ctx.server.storage.pending_transactions();
    if not(pending_txs.is_empty()) {
        tracing::error!(pending_txs = ?pending_txs.len(), "cannot change to follower mode with pending transactions");
        return Err(StorageError::PendingTransactionsExist {
            pending_txs: pending_txs.len(),
        }
        .into());
    }

    let change_miner_mode_result = change_miner_mode(MinerMode::External, &ctx).await;
    if let Err(e) = change_miner_mode_result {
        tracing::error!(reason = ?e, "failed to change miner mode");
        return Err(e);
    }
    tracing::info!("miner mode changed to external successfully");

    GlobalState::set_node_mode(NodeMode::Follower);
    ctx.server.storage.clear_cache();
    tracing::info!("storage cache cleared");

    tracing::info!("initializing importer");
    let init_importer_result = stratus_init_importer(params, Arc::clone(&ctx), ext).await;
    match init_importer_result {
        Ok(_) => tracing::info!("importer initialized successfully"),
        Err(StratusError::Importer(ImporterError::AlreadyRunning)) => {
            tracing::warn!("importer is already running, continuing");
        }
        Err(e) => {
            tracing::error!(reason = ?e, "failed to initialize importer, reverting node mode to leader");
            GlobalState::set_node_mode(NodeMode::Leader);
            return Err(e);
        }
    }
    tracing::info!("node mode changed to follower successfully");

    Ok(json!(true))
}

async fn stratus_init_importer(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    ext.authentication().auth_admin()?;
    let (params, external_rpc) = next_rpc_param::<String>(params.sequence())?;
    let (params, external_rpc_ws) = next_rpc_param::<String>(params)?;
    let (params, raw_external_rpc_timeout) = next_rpc_param::<String>(params)?;
    let (_, raw_sync_interval) = next_rpc_param::<String>(params)?;

    let external_rpc_timeout = parse_duration(&raw_external_rpc_timeout).map_err(|e| {
        tracing::error!(reason = ?e, "failed to parse external_rpc_timeout");
        ImporterError::ConfigParseError
    })?;

    let sync_interval = parse_duration(&raw_sync_interval).map_err(|e| {
        tracing::error!(reason = ?e, "failed to parse sync_interval");
        ImporterError::ConfigParseError
    })?;

    let importer_config = ImporterConfig {
        external_rpc: Some(external_rpc),
        external_rpc_ws: Some(external_rpc_ws),
        external_rpc_timeout,
        sync_interval,
        // These values were previously configurable via environment variables only;
        // now they use the same defaults as `[importer]` in the config file.
        enable_block_changes_replication: false,
        async_threads: 4,
        forward_access_list: true,
        stop_at_block: None,
    };

    importer_config.init_follower_importer(ctx).await
}

async fn stratus_shutdown_importer(_: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    ext.authentication().auth_admin()?;
    if GlobalState::get_node_mode() != NodeMode::Follower {
        tracing::error!("node is currently not a follower");
        return Err(StateError::StratusNotFollower.into());
    }

    if GlobalState::is_importer_shutdown() && ctx.server.read_importer().is_none() {
        tracing::error!("importer is already shut down");
        return Err(ImporterError::AlreadyShutdown.into());
    }

    ctx.server.set_importer(None);
    let importer_runtime = ctx.server.take_importer_runtime();

    const TASK_NAME: &str = "rpc-server::importer-shutdown";
    GlobalState::shutdown_importer_from(TASK_NAME, "received importer shutdown request");

    if let Some(importer_runtime) = importer_runtime
        && let Err(error) = importer_runtime.shutdown().await
    {
        tracing::error!(reason = ?error, "failed to shutdown dedicated importer runtime");
        return Err(ImporterError::InitError.into());
    }

    Ok(json!(true))
}

async fn stratus_change_miner_mode(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    ext.authentication().auth_admin()?;
    let (_, mode_str) = next_rpc_param::<String>(params.sequence())?;

    let mode = MinerMode::from_str(&mode_str).map_err(|e| {
        tracing::error!(reason = ?e, "failed to parse miner mode");
        RpcError::MinerModeParamInvalid
    })?;

    change_miner_mode(mode, &ctx).await
}

/// Tries changing miner mode, returns `Ok(true)` if changed, and `Ok(false)` if no changing was necessary.
///
/// This function also enables the miner after changing it.
async fn change_miner_mode(new_mode: MinerMode, ctx: &RpcContext) -> Result<JsonValue, StratusError> {
    if GlobalState::is_transactions_enabled() {
        tracing::error!("cannot change miner mode while transactions are enabled");
        return Err(StateError::TransactionsEnabled.into());
    }

    let previous_mode = ctx.server.miner.mode();

    if previous_mode == new_mode {
        tracing::warn!(?new_mode, current = ?new_mode, "miner mode already set, skipping");
        return Ok(json!(false));
    }

    if not(ctx.server.miner.is_paused()) && previous_mode.is_interval() {
        return log_and_err!("can't change miner mode from Interval without pausing it first").map_err(Into::into);
    }

    match new_mode {
        MinerMode::External => {
            tracing::info!("changing miner mode to External");

            let pending_txs = ctx.server.storage.pending_transactions();
            if not(pending_txs.is_empty()) {
                tracing::error!(pending_txs = ?pending_txs.len(), "cannot change miner mode to External with pending transactions");
                return Err(StorageError::PendingTransactionsExist {
                    pending_txs: pending_txs.len(),
                }
                .into());
            }

            ctx.server.miner.switch_to_external_mode().await;
        }
        MinerMode::Interval(duration) => {
            tracing::info!(duration = ?duration, "changing miner mode to Interval");

            if ctx.server.read_importer().is_some() {
                tracing::error!("cannot change miner mode to Interval with consensus set");
                return Err(ConsensusError::Set.into());
            }

            ctx.server.miner.start_interval_mining(duration).await;
        }
        MinerMode::Automine => {
            return log_and_err!("Miner mode change to 'automine' is unsupported.").map_err(Into::into);
        }
    }

    Ok(json!(true))
}

fn stratus_enable_unknown_clients(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_unknown_client_enabled(true);
    Ok(GlobalState::is_unknown_client_enabled())
}

fn stratus_disable_unknown_clients(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_unknown_client_enabled(false);
    Ok(GlobalState::is_unknown_client_enabled())
}

fn stratus_block_client(params: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<Vec<String>, StratusError> {
    ext.authentication().auth_admin()?;
    let (_, client) = next_rpc_param::<String>(params.sequence())?;
    GlobalState::add_blocked_client(&client);
    Ok(GlobalState::list_blocked_clients())
}

fn stratus_unblock_client(params: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<Vec<String>, StratusError> {
    ext.authentication().auth_admin()?;
    let (_, client) = next_rpc_param::<String>(params.sequence())?;
    GlobalState::remove_blocked_client(&client);
    Ok(GlobalState::list_blocked_clients())
}

fn stratus_clear_blocked_clients(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<Vec<String>, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::clear_blocked_clients();
    Ok(GlobalState::list_blocked_clients())
}

fn stratus_enable_transactions(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_transactions_enabled(true);
    Ok(GlobalState::is_transactions_enabled())
}

fn stratus_disable_transactions(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_transactions_enabled(false);
    Ok(GlobalState::is_transactions_enabled())
}

fn stratus_enable_miner(_: Params<'_>, ctx: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    ctx.server.miner.unpause();
    Ok(true)
}

fn stratus_disable_miner(_: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    ctx.server.miner.pause()?;
    Ok(false)
}

/// Returns the count of executed transactions waiting to enter the next block.
fn stratus_pending_transactions_count(_: Params<'_>, ctx: &RpcContext, _: &Extensions) -> usize {
    ctx.server.storage.pending_transactions().len()
}

fn stratus_disable_restart_on_unhealthy(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_restart_on_unhealthy(false);
    Ok(GlobalState::restart_on_unhealthy())
}

fn stratus_enable_restart_on_unhealthy(_: Params<'_>, _: &RpcContext, ext: &Extensions) -> Result<bool, StratusError> {
    ext.authentication().auth_admin()?;
    GlobalState::set_restart_on_unhealthy(true);
    Ok(GlobalState::restart_on_unhealthy())
}

/// Emit the kafka events for the transactions in a block on-demand.
async fn stratus_emit_block_events(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<(), StratusError> {
    ext.authentication().auth_admin()?;
    let (params, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let (_, kafka_config_override) = next_rpc_param_or_default::<Option<KafkaConfig>>(params)?;

    let Some(block) = ctx.server.storage.read_block(filter)? else {
        return Err(StorageError::BlockNotFound { filter }.into());
    };

    let kafka_config = kafka_config_override.as_ref().or(ctx.server.app_config.kafka_config.as_ref());
    let Some(kafka_connector) = kafka_config.map(|inner| inner.init()).transpose()? else {
        return Err(StateError::Misconfigured {
            details: "kafka configuration is not set",
        }
        .into());
    };

    send_block_to_kafka(&Some(kafka_connector), &block).await?;

    Ok(())
}

// -----------------------------------------------------------------------------
// Stratus - State
// -----------------------------------------------------------------------------

fn stratus_version(_: Params<'_>, _: &RpcContext, _: &Extensions) -> Result<JsonValue, StratusError> {
    Ok(build_info::as_json())
}

fn stratus_config(_: Params<'_>, ctx: &RpcContext, ext: &Extensions) -> Result<StratusConfig, StratusError> {
    ext.authentication().auth_admin()?;
    Ok(ctx.server.app_config.clone())
}

fn stratus_state(_: Params<'_>, ctx: &RpcContext, _: &Extensions) -> Result<JsonValue, StratusError> {
    Ok(GlobalState::get_global_state_as_json(ctx))
}

async fn stratus_get_subscriptions(_: Params<'_>, ctx: Arc<RpcContext>, _: Extensions) -> Result<JsonValue, StratusError> {
    // NOTE: this is a workaround for holding only one lock at a time
    let pending_txs = serde_json::to_value(ctx.subs.pending_txs.read().await.values().collect_vec()).expect_infallible();
    let new_heads = serde_json::to_value(ctx.subs.new_heads.read().await.values().collect_vec()).expect_infallible();
    let logs = serde_json::to_value(ctx.subs.logs.read().await.values().flat_map(HashMap::values).collect_vec()).expect_infallible();

    let response = json!({
        "newPendingTransactions": pending_txs,
        "newHeads": new_heads,
        "logs": logs,
    });
    Ok(response)
}

// -----------------------------------------------------------------------------
// Blockchain
// -----------------------------------------------------------------------------

async fn net_listening(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    let net_listening = stratus_health(params, ctx, ext).await;

    tracing::info!(net_listening = ?net_listening, "network listening status");

    net_listening
}

fn net_version(_: Params<'_>, ctx: &RpcContext, _: &Extensions) -> String {
    ctx.server.chain_id.to_string()
}

fn eth_chain_id(_: Params<'_>, ctx: &RpcContext, _: &Extensions) -> String {
    hex_num(ctx.server.chain_id)
}

fn web3_client_version(_: Params<'_>, ctx: &RpcContext, _: &Extensions) -> String {
    ctx.client_version.to_owned()
}

// -----------------------------------------------------------------------------
// Gas
// -----------------------------------------------------------------------------

fn eth_gas_price(_: Params<'_>, _: &RpcContext, _: &Extensions) -> String {
    hex_zero()
}

// -----------------------------------------------------------------------------
// Block
// -----------------------------------------------------------------------------

fn eth_block_number(_params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_blockNumber", block_number = field::Empty).entered();

    // execute
    let block_number = ctx.server.storage.read_mined_block_number();
    Span::with(|s| s.rec_str("block_number", &block_number));

    Ok(to_json_value(block_number))
}

fn stratus_get_block_and_receipts(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<Box<RawValue>, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::stratus_getBlockAndReceipts").entered();

    // parse params
    let (sequence, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let pagination = pagination::parse_request(sequence)?;

    let response_format = pagination.as_ref().and_then(|params| params.format).unwrap_or_default();

    // track
    tracing::info!(%filter, %response_format, "reading block and receipts");

    // serialize in the requested format, reading the stored shape directly when possible
    let Some(value) = (match response_format {
        ResponseFormat::Stratus => ctx.server.storage.read_block_rocksdb(filter)?.map(|block| {
            tracing::info!(%filter, "block with transactions found");
            to_json_value(block)
        }),
        ResponseFormat::Alloy => ctx.server.storage.read_block(filter)?.map(|block| {
            tracing::info!(%filter, "block with transactions found");
            let receipts = block.transactions.iter().cloned().map(AlloyReceipt::from).collect::<Vec<_>>();
            json!({
                "block": block.to_json_rpc_with_full_transactions(),
                "receipts": receipts,
            })
        }),
    }) else {
        tracing::info!(%filter, "block not found");
        return Ok(to_raw_value(&JsonValue::Null).expect_infallible());
    };

    pagination::respond(value, pagination, ctx.server.rpc_config.rpc_max_response_size_bytes)
}

fn stratus_get_block_with_changes(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<Box<RawValue>, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::stratus_getBlockWithChanges").entered();

    // parse params
    let (sequence, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let pagination = pagination::parse_request(sequence)?;

    // track
    tracing::info!(%filter, "reading block and changes");

    let Some(block) = ctx.server.storage.read_block_with_changes(filter)? else {
        tracing::info!(%filter, "block not found");
        return Ok(to_raw_value(&JsonValue::Null).expect_infallible());
    };

    tracing::info!(%filter, "block with changes found");

    pagination::respond(json!(block), pagination, ctx.server.rpc_config.rpc_max_response_size_bytes)
}

fn eth_get_block_by_hash(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    let _middleware_enter = ext.enter_middleware_span();

    let _method_enter = info_span!(
        "rpc::eth_getBlockByHash",
        filter = field::Empty,
        block_number = field::Empty,
        found = field::Empty
    )
    .entered();

    let (params, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let (_, full_transactions) = next_rpc_param::<bool>(params)?;

    match &filter {
        BlockFilter::Hash(_) => (),
        _ => return Err(StratusError::RPC(RpcError::ParameterInvalid)),
    }

    eth_get_block_by_selector(filter, full_transactions, ctx)
}

fn eth_get_block_by_number(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    let _middleware_enter = ext.enter_middleware_span();

    let _method_enter = info_span!(
        "rpc::eth_getBlockByNumber",
        filter = field::Empty,
        block_number = field::Empty,
        found = field::Empty
    )
    .entered();

    let (params, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let (_, full_transactions) = next_rpc_param::<bool>(params)?;

    match &filter {
        BlockFilter::Earliest | BlockFilter::Latest | BlockFilter::Number(_) | BlockFilter::Pending => (),
        _ => return Err(StratusError::RPC(RpcError::ParameterInvalid)),
    }

    eth_get_block_by_selector(filter, full_transactions, ctx)
}

#[inline(always)]
fn eth_get_block_by_selector(filter: BlockFilter, full_transactions: bool, ctx: Arc<RpcContext>) -> Result<JsonValue, StratusError> {
    // track
    Span::with(|s| s.rec_str("filter", &filter));
    tracing::info!(%filter, %full_transactions, "reading block");

    // execute
    let block = ctx.server.storage.read_block(filter)?;
    Span::with(|s| {
        s.record("found", block.is_some());
        if let Some(ref block) = block {
            s.rec_str("block_number", &block.number());
        }
    });
    match (block, full_transactions) {
        (Some(block), true) => {
            tracing::info!(%filter, "block with full transactions found");
            Ok(block.to_json_rpc_with_full_transactions())
        }
        (Some(block), false) => {
            tracing::info!(%filter, "block with only hashes found");
            Ok(block.to_json_rpc_with_transactions_hashes())
        }
        (None, _) => {
            tracing::info!(%filter, "block not found");
            Ok(JsonValue::Null)
        }
    }
}

fn eth_get_uncle_by_block_hash_and_index(_: Params<'_>, _: &RpcContext, _: &Extensions) -> Result<JsonValue, StratusError> {
    Ok(JsonValue::Null)
}

fn stratus_get_block_by_timestamp(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!(
        "rpc::stratus_getBlockByTimestamp",
        timestamp = field::Empty,
        block_number = field::Empty,
        found = field::Empty
    )
    .entered();

    let (params, filter) = next_rpc_param::<BlockFilter>(params.sequence())?;
    let (_, full_transactions) = next_rpc_param::<bool>(params)?;

    match &filter {
        BlockFilter::Timestamp { .. } => (),
        _ => return Err(StratusError::RPC(RpcError::ParameterInvalid)),
    }

    eth_get_block_by_selector(filter, full_transactions, ctx)
}

// -----------------------------------------------------------------------------
// Transaction
// -----------------------------------------------------------------------------

fn eth_get_transaction_by_hash(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getTransactionByHash", tx_hash = field::Empty, found = field::Empty).entered();

    // parse params
    let (_, tx_hash) = next_rpc_param::<Hash>(params.sequence())?;

    // track
    Span::with(|s| s.rec_str("tx_hash", &tx_hash));
    tracing::info!(%tx_hash, "reading transaction");

    // execute
    let tx = ctx.server.storage.read_transaction(tx_hash)?;
    Span::with(|s| {
        s.record("found", tx.is_some());
    });

    match tx {
        Some(tx) => {
            tracing::info!(%tx_hash, "transaction found");
            Ok(tx.to_json_rpc_transaction())
        }
        None => {
            tracing::info!(%tx_hash, "transaction not found");
            Ok(JsonValue::Null)
        }
    }
}

fn rpc_get_transaction_receipt(params: Params<'_>, ctx: Arc<RpcContext>) -> Result<Option<TransactionStage>, StratusError> {
    // parse params
    let (_, tx_hash) = next_rpc_param::<Hash>(params.sequence())?;

    // track
    Span::with(|s| s.rec_str("tx_hash", &tx_hash));
    tracing::info!("reading transaction receipt");

    // execute
    let tx = ctx.server.storage.read_transaction(tx_hash)?;
    Span::with(|s| {
        s.record("found", tx.is_some());
    });

    Ok(tx)
}

fn eth_get_transaction_receipt(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getTransactionReceipt", tx_hash = field::Empty, found = field::Empty).entered();

    match rpc_get_transaction_receipt(params, ctx)? {
        Some(tx) => {
            tracing::info!("transaction receipt found");
            Ok(tx.to_json_rpc_receipt())
        }
        None => {
            tracing::info!("transaction receipt not found");
            Ok(JsonValue::Null)
        }
    }
}

fn stratus_get_transaction_result(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::stratus_get_transaction_result", tx_hash = field::Empty, found = field::Empty).entered();

    match rpc_get_transaction_receipt(params, ctx)? {
        Some(tx) => {
            tracing::info!("transaction receipt found");
            Ok(to_json_value(tx.to_result().result))
        }
        None => {
            tracing::info!("transaction receipt not found");
            Ok(JsonValue::Null)
        }
    }
}

fn eth_estimate_gas(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_estimateGas", tx_from = field::Empty, tx_to = field::Empty).entered();

    // parse params
    let (_, call) = next_rpc_param::<CallInput>(params.sequence())?;

    // track
    Span::with(|s| {
        s.rec_opt("tx_from", &call.from);
        s.rec_opt("tx_to", &call.to);
    });
    tracing::info!("executing eth_estimateGas");

    // execute
    if let Some(to_address) = call.to
        && !call.data.is_empty()
    {
        ctx.server.executor.validate_to_is_contract(to_address, TargetState::Latest)?;
    }

    let block_number = ctx.server.storage.read_mined_block_number();

    match ctx
        .server
        .executor
        .execute_local_call::<CallExecutionOutput>(call, TargetState::LatestPinned(block_number))
    {
        // result is success
        Ok(result) if result.success => {
            tracing::info!(tx_output = %result.output, "executed eth_estimateGas with success");
            let overestimated_gas = (result.gas_used.as_u64()) as f64 * 1.1;
            Ok(hex_num(U256::from(overestimated_gas as u64)))
        }

        // result is failure
        Ok(result) => {
            tracing::warn!(tx_output = %result.output, "executed eth_estimateGas with failure");
            Err(ExecutorError::RevertedCall { output: result.output }.into())
        }

        // internal error
        Err(e) => {
            tracing::warn!(reason = ?e, "failed to execute eth_estimateGas");
            Err(e)
        }
    }
}

fn rpc_call(params: Params<'_>, ctx: Arc<RpcContext>) -> Result<CallExecutionOutput, StratusError> {
    // parse params
    let (params, call) = next_rpc_param::<CallInput>(params.sequence())?;
    let (_, filter) = next_rpc_param_or_default::<BlockFilter>(params)?;

    // track
    Span::with(|s| {
        s.rec_opt("tx_from", &call.from);
        s.rec_opt("tx_to", &call.to);
        s.rec_str("filter", &filter);
    });
    tracing::info!(%filter, "executing eth_call");

    // execute
    let target_state = ctx.server.storage.translate_to_pinned_target_state(filter)?;

    if let Some(to_address) = call.to
        && !call.data.is_empty()
    {
        ctx.server.executor.validate_to_is_contract(to_address, target_state)?;
    }

    ctx.server.executor.execute_local_call(call, target_state)
}

fn eth_call(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_call", tx_from = field::Empty, tx_to = field::Empty, filter = field::Empty).entered();

    match rpc_call(params, ctx) {
        // result is success
        Ok(result) if result.is_success() => {
            tracing::info!(tx_output = %result.output, "executed eth_call with success");
            Ok(hex_data(result.output))
        }
        // result is failure
        Ok(result) => {
            tracing::warn!(tx_output = %result.output, "executed eth_call with failure");
            Err(ExecutorError::RevertedCall { output: result.output }.into())
        }
        // internal error
        Err(e) => {
            tracing::warn!(reason = ?e, "failed to execute eth_call");
            Err(e)
        }
    }
}

fn debug_trace_transaction(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::debug_traceTransaction", tx_hash = field::Empty,).entered();

    let (params, tx_hash) = next_rpc_param::<Hash>(params.sequence())?;
    let (_, opts) = next_rpc_param_or_default::<Option<GethDebugTracingOptions>>(params)?;
    let trace_unsuccessful_only = ctx
        .server
        .rpc_config
        .rpc_debug_trace_unsuccessful_only
        .as_ref()
        .is_some_and(|inner| inner.contains(ext.rpc_client()));

    match ctx.server.executor.trace_transaction(tx_hash, opts, trace_unsuccessful_only) {
        Ok(result) => {
            tracing::info!(?tx_hash, "executed debug_traceTransaction successfully");

            // Enhance GethTrace with decoded information using serialization approach
            let enhanced_response = enhance_trace_with_decoded_info(&result);

            Ok(enhanced_response)
        }
        Err(err) => {
            tracing::warn!(?err, "error executing debug_traceTransaction");
            Err(err)
        }
    }
}

fn stratus_call(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::stratus_call", tx_from = field::Empty, tx_to = field::Empty, filter = field::Empty).entered();

    match rpc_call(params, ctx) {
        // result is success
        Ok(result) if result.is_success() => {
            tracing::info!(tx_output = %result.output, "executed stratus_call with success");
            Ok(hex_data(result.output))
        }
        // result is failure
        Ok(result) => {
            tracing::warn!(tx_output = %result.output, "executed stratus_call with failure");
            Err(ExecutorError::RevertedCallWithReason {
                reason: (&result.output).into(),
            }
            .into())
        }
        // internal error
        Err(e) => {
            tracing::warn!(reason = ?e, "failed to execute stratus_call");
            Err(e)
        }
    }
}

fn stratus_access_list(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::stratus_accessList", tx_from = field::Empty, tx_to = field::Empty).entered();

    // parse params
    let (_, call) = next_rpc_param::<CallInput>(params.sequence())?;

    // track
    Span::with(|s| {
        s.rec_opt("tx_from", &call.from);
        s.rec_opt("tx_to", &call.to);
    });
    tracing::info!("executing stratus_accessList");

    // execute
    if let Some(to_address) = call.to
        && !call.data.is_empty()
    {
        ctx.server.executor.validate_to_is_contract(to_address, TargetState::Latest)?;
    }

    ctx.server
        .executor
        .execute_local_call::<AccessListOutput>(call, TargetState::Latest)
        .map(to_json_value)
        .inspect(|_| tracing::info!("executed stratus_accessList with success"))
        .inspect_err(|e| tracing::warn!(reason = ?e, "failed to execute stratus_accessList"))
}

pub fn eth_send_raw_transaction<'a>(
    mut request: Request<'a>,
    ctx: Arc<RpcContext>,
    span: Span,
    with_receipt: bool,
) -> Result<(BoxFuture<'a, MethodResponse>, Option<TransactionTracingIdentifiers>), StratusError> {
    let enter = span.enter();
    let params = request.params();
    let id = request.id().into_owned();
    let (params, data) = next_rpc_param::<Bytes>(params.sequence())?;
    let (_, access_list) = next_rpc_param_or_default::<Option<AccessListOutput>>(params)?;
    let input = parse_rpc_rlp::<TransactionInput>(&data)?;
    let tracing_identifiers = TransactionTracingIdentifiers::from_transaction_input(&input).ok();

    Span::with(|s| {
        if let Some(ref tx) = tracing_identifiers {
            tx.record_span(s);
        }
    });
    drop(enter);

    request.extensions_mut().insert(span.clone());

    let ext = request.extensions;
    let ext_clone = ext.clone();

    let future = {
        let prepared_handle = tokio::task::spawn_blocking(move || _prepare_eth_send_raw_transaction(input, data, access_list, ctx, ext, with_receipt));
        async move {
            let prepared = prepared_handle.await;

            let response = match prepared {
                Ok(Ok(PreparedRawTransaction::Complete(result))) => MethodResponse::response(id, result.into_response(), usize::MAX),
                Ok(Ok(PreparedRawTransaction::Forward {
                    importer,
                    tx_hash,
                    data,
                    access_list,
                })) => {
                    let result = if with_receipt {
                        importer.forward_and_get_receipt(tx_hash, data, access_list).await.map(to_json_value)
                    } else {
                        importer.forward(tx_hash, data, access_list).await.map(|hash| to_json_value(hex_data(hash)))
                    };
                    MethodResponse::response(id, result.into_response(), usize::MAX)
                }
                Ok(Err(err)) => MethodResponse::response(id, Err::<JsonValue, _>(err).into_response(), usize::MAX),
                Err(err) => {
                    tracing::error!("Join error for blocking RPC method: {:?}", err);
                    MethodResponse::error(
                        Id::Null,
                        StratusError::Unexpected(crate::eth::types::UnexpectedError::Unexpected(anyhow::anyhow!(err))),
                    )
                }
            };
            response.with_extensions(ext_clone)
        }
    }
    .instrument(span)
    .boxed();
    Ok((future, tracing_identifiers))
}

enum PreparedRawTransaction {
    Complete(Result<JsonValue, StratusError>),
    Forward {
        importer: Arc<ImporterConsensus>,
        tx_hash: Hash,
        data: Bytes,
        access_list: Option<AccessListOutput>,
    },
}

fn _prepare_eth_send_raw_transaction(
    tx: TransactionInput,
    data: Bytes,
    access_list: Option<AccessListOutput>,
    ctx: Arc<RpcContext>,
    ext: Extensions,
    with_receipt: bool,
) -> Result<PreparedRawTransaction, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!(
        "rpc::eth_sendRawTransaction",
        with_receipt,
        tx_hash = field::Empty,
        tx_from = field::Empty,
        tx_to = field::Empty,
        tx_nonce = field::Empty
    )
    .entered();

    let tx_hash = tx.transaction_info.hash;

    // track
    Span::with(|s| {
        s.rec_str("tx_hash", &tx_hash);
        s.rec_str("tx_from", &tx.signer());
        s.rec_opt("tx_to", &tx.execution_info.to);
        s.rec_str("tx_nonce", &tx.execution_info.nonce);
    });

    if not(GlobalState::is_transactions_enabled()) {
        tracing::warn!(%tx_hash, "failed to execute eth_sendRawTransaction because transactions are disabled");
        return Err(StateError::TransactionsDisabled.into());
    }

    // Validate the target account before executing or forwarding the transaction.
    if let Some(to_address) = tx.execution_info.to
        && !tx.execution_info.input.is_empty()
    {
        ctx.server.executor.validate_to_is_contract(to_address, TargetState::Pending)?;
    };

    // Execute locally, or prepare synchronous access-list work before forwarding asynchronously.
    match GlobalState::get_node_mode() {
        NodeMode::Leader | NodeMode::FakeLeader => {
            let result = if with_receipt {
                ctx.server.executor.execute_local_transaction(tx, access_list).and_then(|()| {
                    ctx.server
                        .storage
                        .read_transaction(tx_hash)?
                        .map(AlloyReceipt::from)
                        .map(to_json_value)
                        .ok_or_else(|| {
                            StorageError::Unexpected {
                                msg: format!("executed transaction {tx_hash} must have a stored receipt"),
                            }
                            .into()
                        })
                })
            } else {
                ctx.server
                    .executor
                    .execute_local_transaction(tx, access_list)
                    .map(|()| to_json_value(hex_data(tx_hash)))
            }
            .inspect_err(|e| tracing::warn!(reason = ?e, ?tx_hash, with_receipt, "failed to execute transaction submission"));
            Ok(PreparedRawTransaction::Complete(result))
        }
        NodeMode::Follower => match ctx.server.read_importer() {
            Some(importer) => {
                let access_list = importer.prepare_forward_access_list(tx)?;
                Ok(PreparedRawTransaction::Forward {
                    importer,
                    tx_hash,
                    data,
                    access_list,
                })
            }
            None => {
                tracing::error!("unable to forward transaction because consensus is temporarily unavailable for follower node");
                Err(ConsensusError::Unavailable.into())
            }
        },
    }
}

// -----------------------------------------------------------------------------
// Logs
// -----------------------------------------------------------------------------

fn eth_get_logs(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<JsonValue, StratusError> {
    const MAX_BLOCK_RANGE: u64 = 5_000;

    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!(
        "rpc::eth_getLogs",
        filter = field::Empty,
        filter_from = field::Empty,
        filter_to = field::Empty,
        filter_range = field::Empty,
        filter_event = field::Empty
    )
    .entered();

    // parse params
    let (_, filter_input) = next_rpc_param_or_default::<LogFilterInput>(params.sequence())?;
    let mut filter = filter_input.parse(&ctx.server.storage)?;

    // for this operation, the filter always need the end block specified to calculate the difference
    let to_block = match filter.to_block {
        Some(block) => block,
        None => {
            let block = ctx.server.storage.read_mined_block_number();
            filter.to_block = Some(block);
            block
        }
    };
    let blocks_in_range = filter.from_block.count_to(to_block);

    let event_name = codegen::event_names_from_filter(&filter);

    // track
    Span::with(|s| {
        s.rec_str("filter", &to_json_string(&filter));
        s.rec_str("filter_from", &filter.from_block);
        s.rec_str("filter_to", &to_block);
        s.rec_str("filter_range", &blocks_in_range);
        s.rec_str("filter_event", &event_name);
    });
    tracing::info!(?filter, filter_event = %event_name, "reading logs");

    // check range
    if blocks_in_range > MAX_BLOCK_RANGE || blocks_in_range == 0 {
        return Err(RpcError::BlockRangeInvalid {
            actual: blocks_in_range as i128,
            max: Some(MAX_BLOCK_RANGE),
        }
        .into());
    }

    // execute
    let logs = ctx.server.storage.read_logs(&filter)?;
    Ok(JsonValue::Array(logs.into_iter().map(|x| x.to_json_rpc_log()).collect()))
}

// -----------------------------------------------------------------------------
// Account
// -----------------------------------------------------------------------------

fn eth_accounts(_: Params<'_>, _ctx: &RpcContext, _: &Extensions) -> Result<JsonValue, StratusError> {
    Ok(json!([]))
}

fn eth_get_transaction_count(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getTransactionCount", address = field::Empty, filter = field::Empty).entered();

    // pare params
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, filter) = next_rpc_param_or_default::<BlockFilter>(params)?;

    // track
    Span::with(|s| {
        s.rec_str("address", &address);
        s.rec_str("address", &filter);
    });
    tracing::info!(%address, %filter, "reading account nonce");

    let target_state = ctx.server.storage.translate_to_target_state(filter)?;
    let (account, _) = ctx.server.storage.read_account(address, target_state)?;
    Ok(hex_num(account.nonce))
}

fn eth_get_balance(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getBalance", address = field::Empty, filter = field::Empty).entered();

    // parse params
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, filter) = next_rpc_param_or_default::<BlockFilter>(params)?;

    // track
    Span::with(|s| {
        s.rec_str("address", &address);
        s.rec_str("filter", &filter);
    });
    tracing::info!(%address, %filter, "reading account native balance");

    // execute
    let target_state = ctx.server.storage.translate_to_target_state(filter)?;
    let (account, _) = ctx.server.storage.read_account(address, target_state)?;
    Ok(hex_num(account.balance))
}

fn eth_get_code(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getCode", address = field::Empty, filter = field::Empty).entered();

    // parse params
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (_, filter) = next_rpc_param_or_default::<BlockFilter>(params)?;

    // track
    Span::with(|s| {
        s.rec_str("address", &address);
        s.rec_str("filter", &filter);
    });

    // execute
    let target_state = ctx.server.storage.translate_to_target_state(filter)?;
    let (account, _) = ctx.server.storage.read_account(address, target_state)?;

    Ok(account.bytecode.map(|bytecode| hex_data(bytecode.original_bytes())).unwrap_or_else(hex_null))
}

// -----------------------------------------------------------------------------
// Subscriptions
// -----------------------------------------------------------------------------

async fn eth_subscribe(params: Params<'_>, pending: PendingSubscriptionSink, ctx: Arc<RpcContext>, ext: Extensions) -> impl IntoSubscriptionCloseResponse {
    // `middleware_enter` created to be used as a parent by `method_span`
    let middleware_enter = ext.enter_middleware_span();
    let method_span = info_span!("rpc::eth_subscribe", subscription = field::Empty, subscription_event = field::Empty);
    drop(middleware_enter);

    async move {
        // parse params
        let client = ext.rpc_client();
        let (params, event) = match next_rpc_param::<String>(params.sequence()) {
            Ok((params, event)) => (params, event),
            Err(e) => {
                pending.reject(StratusError::from(e)).await;
                return Ok(());
            }
        };

        // check subscription limits
        if let Err(e) = ctx.subs.check_client_subscriptions(ctx.server.rpc_config.rpc_max_subscriptions, client).await {
            pending.reject(e).await;
            return Ok(());
        }

        // track
        Span::with(|s| s.rec_str("subscription", &event));
        tracing::info!(%event, "subscribing to rpc event");

        // execute
        match event.deref() {
            "newPendingTransactions" => {
                ctx.subs.add_new_pending_txs_subscription(client, pending.accept().await?).await;
            }

            "newHeads" => {
                ctx.subs.add_new_heads_subscription(client, pending.accept().await?).await;
            }

            "logs" => {
                let (_, filter_input) = next_rpc_param_or_default::<LogFilterInput>(params)?;
                let filter = filter_input.parse(&ctx.server.storage)?;

                let event_name = codegen::event_names_from_filter(&filter).to_string();
                Span::with(|s| s.rec_str("subscription_event", &event_name));
                tracing::info!(subscription_event = %event_name, "subscribing to logs with event filter");

                ctx.subs.add_logs_subscription(client, filter, pending.accept().await?).await;
            }

            // unsupported
            event => {
                pending
                    .reject(StratusError::from(RpcError::SubscriptionInvalid { event: event.to_string() }))
                    .await;
            }
        }

        Ok(())
    }
    .instrument(method_span)
    .await
}

// -----------------------------------------------------------------------------
// Storage
// -----------------------------------------------------------------------------

fn eth_get_storage_at(params: Params<'_>, ctx: Arc<RpcContext>, ext: Extensions) -> Result<String, StratusError> {
    // enter span
    let _middleware_enter = ext.enter_middleware_span();
    let _method_enter = info_span!("rpc::eth_getStorageAt", address = field::Empty, index = field::Empty).entered();

    // parse params
    let (params, address) = next_rpc_param::<Address>(params.sequence())?;
    let (params, index) = next_rpc_param::<SlotIndex>(params)?;
    let (_, block_filter) = next_rpc_param_or_default::<BlockFilter>(params)?;

    Span::with(|s| {
        s.rec_str("address", &address);
        s.rec_str("index", &index);
    });

    // execute
    let target_state = ctx.server.storage.translate_to_target_state(block_filter)?;
    let (slot, _) = ctx.server.storage.read_slot(address, index, target_state)?;

    // It must be padded, even if it is zero.
    Ok(hex_num_zero_padded(slot.value.as_u256()))
}

// -----------------------------------------------------------------------------
// Response helpers
// -----------------------------------------------------------------------------

#[inline(always)]
fn hex_data<T: AsRef<[u8]>>(value: T) -> String {
    const_hex::encode_prefixed(value)
}

#[inline(always)]
fn hex_num(value: impl Into<U256>) -> String {
    format!("{:#x}", value.into())
}

#[inline(always)]
fn hex_num_zero_padded(value: impl Into<U256>) -> String {
    let width = 64 + 2; //the prefix is included in the total width
    format!("{:#0width$x}", value.into(), width = width)
}

fn hex_zero() -> String {
    "0x0".to_owned()
}

fn hex_null() -> String {
    "0x".to_owned()
}

/// Enhances trace using serialized JSON modification
fn enhance_trace_with_decoded_info(trace: &GethTrace) -> JsonValue {
    match trace {
        GethTrace::CallTracer(call_frame) => {
            // Serialize first, then enhance
            let mut json = to_json_value(call_frame);
            enhance_serialized_call_frame(&mut json);
            json
        }
        _ => {
            // For non-CallTracer traces, return as-is without enhancement
            to_json_value(trace)
        }
    }
}

fn enhance_serialized_call_frame(json: &mut JsonValue) {
    if let Some(json_obj) = json.as_object_mut() {
        json_obj
            .get("from")
            .and_then(|v| v.as_str())
            .and_then(|s| s.parse::<Address>().ok())
            .and_then(|addr| CONTRACTS.get(addr.as_slice()).map(|s| s.to_string()))
            .and_then(|s| json_obj.insert("decodedFromContract".to_string(), json!(s)));

        json_obj
            .get("to")
            .and_then(|v| if v.is_null() { None } else { v.as_str() })
            .and_then(|s| s.parse::<Address>().ok())
            .and_then(|addr| CONTRACTS.get(addr.as_slice()).map(|s| s.to_string()))
            .and_then(|s| json_obj.insert("decodedToContract".to_string(), json!(s)));

        json_obj
            .get("input")
            .and_then(|v| v.as_str())
            .and_then(|s| const_hex::decode(s.trim_start_matches("0x")).ok())
            .inspect(|input| {
                if let Some(signature) = codegen::function_sig_opt(input) {
                    json_obj.insert("decodedFunctionSignature".to_string(), json!(signature));
                }

                match decode_input_arguments(input) {
                    Ok(args) => {
                        json_obj.insert("decodedFunctionArguments".to_string(), json!(args));
                    }
                    Err(DecodeInputError::InvalidAbi { message }) => {
                        tracing::warn!(
                            message = %message,
                            "Invalid ABI stored"
                        );
                    }
                    _ => (),
                }
            });
        if let Some(calls) = json_obj.get_mut("calls").and_then(|v| v.as_array_mut()) {
            for call in calls {
                enhance_serialized_call_frame(call);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloy_primitives::Address;
    use alloy_primitives::Bytes;
    use alloy_primitives::U256;
    use alloy_rpc_types_trace::geth::CallFrame;

    use super::*;

    fn create_simple_test_call_structure() -> CallFrame {
        // Create deepest level calls (level 3)
        let deep_call_1 = CallFrame {
            from: "0xBfa36148f7c992AFA5519dC51Cc7c11397b98342".parse::<Address>().unwrap(), // Maps to CreditAgentCapybaraV2
            to: Some("0xa9a55a81a4c085ec0c31585aed4cfb09d78dfd53".parse::<Address>().unwrap()), // Maps to BRLCToken
            input: Bytes::from(
                const_hex::decode(
                    "70a08231000000000000000000000000742d35cc6634c0532925a3b8d7c9be8813eeb02e", // balanceOf function
                )
                .unwrap(),
            ),
            output: Some(Bytes::from(
                const_hex::decode("0000000000000000000000000000000000000000000000000de0b6b3a7640000").unwrap(),
            )),
            gas: U256::from(5000),
            gas_used: U256::from(3000),
            execution_gas_used: None,
            state_gas_used: None,
            gas_refund: None,
            state_gas_refund: None,
            value: None,
            typ: "STATICCALL".to_string(),
            error: None,
            revert_reason: None,
            calls: Vec::new(),
            logs: Vec::new(),
        };

        let deep_call_2 = CallFrame {
            from: "0x6ac607aBA84f672C092838a5c32c22907765F666".parse::<Address>().unwrap(), // Maps to CashierRootBrlcCommon
            to: Some("0x6d8da3c039d1d78622f27d4739e1e00b324afaaa".parse::<Address>().unwrap()), // Maps to UsJimToken
            input: Bytes::from(
                const_hex::decode(
                    "dd62ed3e000000000000000000000000742d35cc6634c0532925a3b8d7c9be8813eeb02e000000000000000000000000a0b86a33e6441366ac2ed2e3a8da88e61c66a5e1", // allowance function
                )
                .unwrap(),
            ),
            output: Some(Bytes::from(
                const_hex::decode("ffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff").unwrap(),
            )),
            gas: U256::from(8000),
            gas_used: U256::from(5000),
            execution_gas_used: None,
            state_gas_used: None,
            gas_refund: None,
            state_gas_refund: None,
            value: None,
            typ: "STATICCALL".to_string(),
            error: None,
            revert_reason: None,
            calls: Vec::new(),
            logs: Vec::new(),
        };

        // Create level 2 nested calls using real contract addresses from CONTRACTS map
        let nested_call_1 = CallFrame {
            from: "0xa9a55a81a4c085ec0c31585aed4cfb09d78dfd53".parse::<Address>().unwrap(), // Maps to BrlcToken
            to: Some("0x6d8da3c039d1d78622f27d4739e1e00b324afaaa".parse::<Address>().unwrap()), // Maps to UsJimToken
            input: Bytes::from(
                const_hex::decode(
                    "a9059cbb000000000000000000000000742d35cc6634c0532925a3b8d7c9be8813eeb02e0000000000000000000000000000000000000000000000000de0b6b3a7640000", // transfer function
                )
                .unwrap(),
            ),
            output: Some(Bytes::from(
                const_hex::decode("0000000000000000000000000000000000000000000000000000000000000001").unwrap(),
            )),
            gas: U256::from(21000),
            gas_used: U256::from(20000),
            execution_gas_used: None,
            state_gas_used: None,
            gas_refund: None,
            state_gas_refund: None,
            value: None,
            typ: "CALL".to_string(),
            error: None,
            revert_reason: None,
            calls: vec![deep_call_1],
            logs: Vec::new(),
        };

        let nested_call_2 = CallFrame {
            from: "0x6d8da3c039d1d78622f27d4739e1e00b324afaaa".parse::<Address>().unwrap(), // Maps to BrlcToken
            to: Some("0x6ac607aBA84f672C092838a5c32c22907765F666".parse::<Address>().unwrap()), // Maps to CashierRootBrlcCommon
            input: Bytes::from(
                const_hex::decode(
                    "095ea7b3000000000000000000000000742d35cc6634c0532925a3b8d7c9be8813eeb02e0000000000000000000000000000000000000000000000000de0b6b3a7640000", // approve function
                )
                .unwrap(),
            ),
            output: Some(Bytes::from(
                const_hex::decode("0000000000000000000000000000000000000000000000000000000000000001").unwrap(),
            )),
            gas: U256::from(30000),
            gas_used: U256::from(25000),
            execution_gas_used: None,
            state_gas_used: None,
            gas_refund: None,
            state_gas_refund: None,
            value: None,
            typ: "CALL".to_string(),
            error: None,
            revert_reason: None,
            calls: vec![deep_call_2],
            logs: Vec::new(),
        };

        // Create main call containing nested calls (level 1)
        CallFrame {
            from: "0x742d35Cc6634C0532925a3b8D7C9be8813eeb02e".parse::<Address>().unwrap(),
            to: Some("0xa9a55a81a4c085ec0c31585aed4cfb09d78dfd53".parse::<Address>().unwrap()), // BrlcToken
            input: Bytes::from(
                const_hex::decode(
                    "23b872dd000000000000000000000000742d35cc6634c0532925a3b8d7c9be8813eeb02e000000000000000000000000a0b86a33e6441366ac2ed2e3a8da88e61c66a5e10000000000000000000000000000000000000000000000000de0b6b3a7640000", // transferFrom function
                )
                .unwrap(),
            ),
            output: Some(Bytes::from(
                const_hex::decode("0000000000000000000000000000000000000000000000000000000000000001").unwrap(),
            )),
            gas: U256::from(100000),
            gas_used: U256::from(85000),
            execution_gas_used: None,
            state_gas_used: None,
            gas_refund: None,
            state_gas_refund: None,
            value: None,
            typ: "CALL".to_string(),
            error: None,
            revert_reason: None,
            calls: vec![nested_call_1, nested_call_2],
            logs: Vec::new(),
        }
    }

    #[test]
    fn test_contract_name_decoding() {
        // Create a 3-level structure using real contract addresses
        let test_call = create_simple_test_call_structure();
        let geth_trace = GethTrace::CallTracer(test_call);

        // Enhance the trace with decoded information
        let result = enhance_trace_with_decoded_info(&geth_trace);
        let result_str = serde_json::to_string_pretty(&result).unwrap();

        assert!(result_str.contains("CashierRootBrlcCommon"));
        assert!(result_str.contains("BrlcToken"));
        assert!(result_str.contains("UsJimToken"));
        assert!(result_str.contains("CreditAgentCapybaraV2"));

        // Verify function signature decoding for all the expected functions
        assert!(result_str.contains("transfer(address,uint256)"));
        assert!(result_str.contains("approve(address,uint256)"));
        assert!(result_str.contains("transferFrom(address,address,uint256)"));
        assert!(result_str.contains("balanceOf(address)"));
        assert!(result_str.contains("allowance(address,address)"));
    }

    /// Minimal [`RpcContext`] whose only purpose is carrying the context type required by
    /// `register_methods`; no handler is ever invoked on it.
    fn test_rpc_context() -> RpcContext {
        use crate::eth::executor::ExecutorConfig;
        use crate::eth::rpc::subscriptions::RpcSubscriptionsConnected;

        let storage = Arc::new(StratusStorage::new_test().expect("test storage"));
        let miner = Arc::new(Miner::new(Arc::clone(&storage), MinerMode::External));
        let executor = Arc::new(Executor::new(Arc::clone(&storage), Arc::clone(&miner), ExecutorConfig::default()));
        let server = Arc::new(Server {
            storage,
            executor,
            miner,
            importer: Arc::new(RwLock::new(None)),
            importer_runtime: Arc::new(RwLock::new(None)),
            exporter_runtime: Arc::new(RwLock::new(None)),
            app_config: StratusConfig::default(),
            rpc_config: RpcServerConfig::default(),
            chain_id: ChainId::from(1u64),
        });
        RpcContext {
            server,
            client_version: "stratus",
            subs: Arc::new(RpcSubscriptionsConnected::default()),
        }
    }

    /// Every enum variant marked as module-registered must be present on the module built by
    /// `register_methods`, and every registered method must have a variant on the enum.
    #[tokio::test]
    async fn register_methods_matches_enum() {
        let module = RpcModule::new(test_rpc_context());
        let module = register_methods(module).expect("register methods");

        let registered: std::collections::HashSet<&'static str> = module.method_names().collect();
        let expected: std::collections::HashSet<&'static str> = RpcMethod::iter()
            .filter(|method| method.is_module_registered())
            .map(|method| method.as_str())
            .collect();

        let missing: Vec<&str> = expected.difference(&registered).copied().collect();
        let unexpected: Vec<&str> = registered.difference(&expected).copied().collect();

        assert!(missing.is_empty(), "enum variants missing from the module: {missing:?}");
        assert!(unexpected.is_empty(), "module methods missing from the enum: {unexpected:?}");
    }
}
