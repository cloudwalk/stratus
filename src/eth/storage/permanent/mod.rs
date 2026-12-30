pub use self::rocks::RocksCfCacheConfig;
pub use self::rocks::RocksPermanentStorage;
pub use self::rocks::RocksStorageState;

pub mod rocks;

use std::path::PathBuf;
use std::time::Duration;

use anyhow::anyhow;
use clap::Parser;
use display_json::DebugAsJson;

use crate::eth::executor::State;
use crate::eth::executor::types::state::Complete;
use crate::eth::genesis::GenesisConfig;
use crate::eth::types::Block;
use crate::ext::duration_serde;
use crate::ext::option_duration_serde;
use crate::ext::parse_duration;
use crate::globals::DATABASE_PATH;

// -----------------------------------------------------------------------------
// Config
// -----------------------------------------------------------------------------

/// Permanent storage configuration.
#[derive(DebugAsJson, Clone, Parser, serde::Serialize)]
pub struct PermanentStorageConfig {
    /// Directory containing RocksDB and transaction journals.
    #[arg(id = "storage.permanent.database_path", long = "database-path", default_value = "data")]
    pub database_path: PathBuf,

    /// The maximum time to wait for the RocksDB `wait_for_compaction` shutdown call.
    #[arg(
        id = "storage.permanent.shutdown_timeout",
        long = "rocks-shutdown-timeout",
        value_parser = parse_duration,
        default_value = "4m"
    )]
    #[serde(rename = "shutdown_timeout", with = "duration_serde")]
    pub rocks_shutdown_timeout: Duration,

    /// Individual cache size configuration for each RocksDB Column Family.
    #[clap(flatten)]
    #[serde(rename = "cf_cache")]
    pub rocks_cf_cache: RocksCfCacheConfig,

    /// Disables sync write for RocksDB (improves performance but reduces durability).
    #[arg(id = "storage.permanent.disable_sync_write", long = "rocks-disable-sync-write")]
    #[serde(rename = "disable_sync_write")]
    pub rocks_disable_sync_write: bool,

    /// Interval for collecting RocksDB column family size metrics.
    #[arg(id = "storage.permanent.cf_size_metrics_interval", long = "rocks-cf-size-metrics-interval", value_parser = parse_duration)]
    #[serde(rename = "cf_size_metrics_interval", with = "option_duration_serde")]
    pub rocks_cf_size_metrics_interval: Option<Duration>,

    /// Minimum number of file descriptors required for RocksDB initialization.
    #[arg(
        id = "storage.permanent.file_descriptors_limit",
        long = "rocks-file-descriptors-limit",
        default_value = Self::DEFAULT_FILE_DESCRIPTORS_LIMIT
    )]
    #[serde(rename = "file_descriptors_limit")]
    pub rocks_file_descriptors_limit: u64,

    /// Path to the genesis.json file.
    #[arg(id = "storage.permanent.genesis_path", long = "genesis-path")]
    pub genesis_path: Option<PathBuf>,
}

#[cfg(test)]
impl Default for PermanentStorageConfig {
    fn default() -> Self {
        Self {
            database_path: PathBuf::from("data"),
            rocks_shutdown_timeout: Duration::from_secs(4 * 60),
            rocks_cf_cache: RocksCfCacheConfig::default(),
            rocks_disable_sync_write: false,
            rocks_cf_size_metrics_interval: None,
            rocks_file_descriptors_limit: Self::default_file_descriptors_limit(),
            genesis_path: None,
        }
    }
}

impl PermanentStorageConfig {
    #[cfg(test)]
    const fn default_file_descriptors_limit() -> u64 {
        if cfg!(feature = "dev") { 65536 } else { 1048576 }
    }

    pub fn genesis_block_and_state(&self) -> anyhow::Result<(Block, State<Complete>)> {
        if let Some(path) = &self.genesis_path
            && path.exists()
        {
            Ok(GenesisConfig::load(path)?.create_block_and_state())
        } else {
            Ok(GenesisConfig::default().create_block_and_state())
        }
    }
}

impl PermanentStorageConfig {
    const DEFAULT_FILE_DESCRIPTORS_LIMIT: &'static str = if cfg!(feature = "dev") { "65536" } else { "1048576" };

    /// Initializes permanent storage implementation.
    pub fn init(&self) -> anyhow::Result<RocksPermanentStorage> {
        tracing::info!(config = ?self, "creating permanent storage");

        let data_directory = self.database_path.clone();
        DATABASE_PATH.set(data_directory.clone()).map_err(|_| anyhow!("DATABASE_PATH is already set"))?;

        let db_path = data_directory.join("rocksdb").to_string_lossy().into_owned();
        tracing::info!(?db_path, "starting rocksdb storage");

        let perm_storage = RocksPermanentStorage::new(
            db_path,
            self.rocks_shutdown_timeout,
            self.rocks_cf_cache.clone(),
            !self.rocks_disable_sync_write,
            #[cfg(feature = "metrics")]
            self.rocks_cf_size_metrics_interval,
            self.rocks_file_descriptors_limit,
        )?;

        if !perm_storage.has_genesis()? {
            let (genesis_block, genesis_state) = self.genesis_block_and_state()?;
            perm_storage.save_block(&genesis_block, genesis_state.finalize())?;
        }

        Ok(perm_storage)
    }
}
