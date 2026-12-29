use std::sync::Arc;

use parking_lot::RwLock;
use stratus::GlobalServices;
use stratus::GlobalState;
use stratus::config::StratusConfig;
use stratus::eth::miner::MinerMode;
use stratus::eth::rpc::RpcServerHandle;
use stratus::eth::rpc::Server;
#[cfg(all(not(target_env = "msvc"), any(feature = "jemalloc", feature = "jeprof")))]
use tikv_jemallocator::Jemalloc;

#[cfg(all(not(target_env = "msvc"), any(feature = "jemalloc", feature = "jeprof")))]
#[global_allocator]
static GLOBAL: Jemalloc = Jemalloc;

fn main() -> anyhow::Result<()> {
    let global_services = GlobalServices::<StratusConfig>::init();
    GlobalState::initialize_node_mode(&global_services.config);
    global_services.runtime.block_on(run(global_services.config))
}

async fn run(config: StratusConfig) -> anyhow::Result<()> {
    // Init services
    let storage = config.storage.init()?;

    // Init miner
    let miner = config.miner.init(Arc::clone(&storage));

    // Init executor
    let executor = config.executor.init(Arc::clone(&storage), Arc::clone(&miner));

    if config.leader {
        storage
            .recover_transaction_journal(&executor, &miner)
            .inspect_err(|err| {
                tracing::error!(
                    ?err,
                    "failed to recover transaction journal, journal files have been moved to /unrecovered on the data dir. Proceeding with startup"
                );
            })
            .ok();
        storage.temp.start_journal()?;
    }

    if let MinerMode::Interval(block_time) = miner.mode() {
        miner.start_interval_mining(block_time).await;
    }

    let (consensus, importer_runtime) = if let Some(importer_config) = &config.importer {
        tracing::info!(?importer_config, "creating importer");
        let kafka_connector = config.kafka_config.as_ref().map(|inner| inner.init()).transpose()?;
        match importer_config
            .init(Arc::clone(&executor), Arc::clone(&miner), Arc::clone(&storage), kafka_connector)
            .await?
        {
            Some((consensus, importer_runtime)) => (Some(consensus), Some(importer_runtime)),
            None => (None, None),
        }
    } else {
        tracing::info!("no importer config, skipping importer");
        (None, None)
    };
    let consensus = Arc::new(RwLock::new(consensus));
    let importer_runtime = Arc::new(RwLock::new(importer_runtime));

    // Init exporter runtime
    let exporter_runtime = config.exporter.init().await?;
    let exporter_runtime = Arc::new(RwLock::new(Some(exporter_runtime)));

    // Init RPC server
    let server = Arc::new(Server::new(
        // Services
        storage,
        executor,
        miner,
        consensus,
        importer_runtime,
        exporter_runtime,
        // Config
        config.clone(),
        config.rpc_server,
        config.executor.executor_chain_id.into(),
    ));
    let rpc = server.start().await?;

    GlobalState::wait_shutdown().await;
    shutdown(&server, rpc).await;

    Ok(())
}

/// Stops the components in reverse start order, so each one stops after everything that uses it.
async fn shutdown(server: &Server, rpc: RpcServerHandle) {
    tracing::info!("shutting down stratus");
    rpc.shutdown().await;
    server.shutdown_exporter().await;
    server.shutdown_importer().await;
    server.executor.shutdown();
    server.miner.shutdown().await;
    server.storage.shutdown().await;
    tracing::info!("stratus shut down");
}
