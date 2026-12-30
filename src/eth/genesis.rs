use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::Path;

use anyhow::Result;
use indexmap::IndexMap;
use revm_state::Bytecode;
use serde::Deserialize;
use serde::Serialize;

use crate::eth::executor::State;
use crate::eth::executor::types::state::AccountChanges;
use crate::eth::executor::types::state::Complete;
use crate::eth::executor::types::state::CompleteValue;
use crate::eth::types::Address;
use crate::eth::types::Block;
use crate::eth::types::BlockHeader;
use crate::eth::types::BlockInfo;
use crate::eth::types::BlockNumber;
use crate::eth::types::Bytes;
use crate::eth::types::Difficulty;
use crate::eth::types::Gas;
use crate::eth::types::Hash;
use crate::eth::types::LogsBloom;
use crate::eth::types::MinerNonce;
use crate::eth::types::Nonce;
use crate::eth::types::PendingBlock;
use crate::eth::types::Size;
use crate::eth::types::Slot;
use crate::eth::types::SlotIndex;
use crate::eth::types::SlotValue;
use crate::eth::types::UnixTime;
use crate::eth::types::Wei;
use crate::eth::types::block::HASH_EMPTY_TRIE;
use crate::eth::types::block::HASH_EMPTY_UNCLES;

/// Type alias for a collection of storage slots in the format (address, slot)
pub type GenesisSlots = Vec<(Address, Slot)>;

/// Represents the configuration of an Ethereum genesis.json file
#[allow(non_snake_case)]
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct GenesisConfig {
    pub config: ChainConfig,
    pub nonce: MinerNonce,
    pub timestamp: UnixTime,
    pub extraData: Bytes,
    pub gasLimit: Gas,
    pub difficulty: Difficulty,
    pub coinbase: Address,
    pub alloc: BTreeMap<Address, GenesisAccount>,
    pub number: BlockNumber,
    pub gasUsed: Gas,
    pub parentHash: Hash,
}

/// Chain configuration in genesis.json
#[allow(non_snake_case)]
#[derive(Debug, Clone, Serialize, serde::Deserialize)]
pub struct ChainConfig {
    pub chainId: u64,
}

/// Account in the genesis.json file
#[derive(Debug, Default, Clone, Serialize, serde::Deserialize)]
pub struct GenesisAccount {
    pub balance: Wei,
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_bytecode")]
    pub code: Option<Bytecode>,
    pub nonce: Nonce,
    pub storage: BTreeMap<SlotIndex, SlotValue>,
}

fn deserialize_bytecode<'de, D>(deserializer: D) -> Result<Option<Bytecode>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let code = Option::<Bytes>::deserialize(deserializer)?;
    Ok(code.filter(|code| !code.0.is_empty()).map(|code| Bytecode::new_raw(code.0.into())))
}

impl From<BTreeMap<Address, GenesisAccount>> for State<Complete> {
    fn from(value: BTreeMap<Address, GenesisAccount>) -> Self {
        let mut state = Self::default();
        for (address, account) in value {
            state.insert_account(
                address,
                AccountChanges {
                    nonce: CompleteValue::Changed(account.nonce),
                    balance: CompleteValue::Changed(account.balance),
                    bytecode: CompleteValue::Changed(account.code),
                },
            );

            for (slot_index, slot_value) in account.storage {
                state.insert_slot(address, slot_index, CompleteValue::Changed(slot_value));
            }
        }

        state
    }
}

impl GenesisConfig {
    /// Loads a genesis configuration from a file.
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let file = File::open(path)?;
        let reader = BufReader::new(file);
        let genesis: GenesisConfig = serde_json::from_reader(reader)?;
        Ok(genesis)
    }

    /// Creates a genesis block from the genesis configuration.
    pub fn create_block_and_state(self) -> (Block, State<Complete>) {
        let state = State::from(self.alloc);
        // Empty pending block to reuse the hash and tx root computations.
        let pending = PendingBlock {
            header: BlockInfo {
                number: self.number,
                timestamp: self.timestamp.into(),
            },
            parent_hash: self.parentHash,
            transactions: IndexMap::new(),
        };
        let tx_root = pending.tx_root();
        let header = BlockHeader {
            number: self.number,
            hash: pending.compute_hash(tx_root),
            transactions_root: tx_root,
            gas_used: self.gasUsed,
            gas_limit: self.gasLimit,
            bloom: LogsBloom::default(),
            timestamp: self.timestamp,
            parent_hash: self.parentHash,
            author: self.coinbase,
            extra_data: self.extraData,
            miner: self.coinbase,
            difficulty: self.difficulty,
            receipts_root: HASH_EMPTY_TRIE,
            uncle_hash: HASH_EMPTY_UNCLES,
            size: Size::default(),
            state_root: HASH_EMPTY_TRIE,
            total_difficulty: Difficulty::default(),
            nonce: self.nonce,
        };

        (Block::new(header, IndexMap::new()), state)
    }
}

impl Default for GenesisConfig {
    fn default() -> Self {
        #[cfg(feature = "dev")]
        let alloc = {
            let mut alloc = BTreeMap::new();
            for account in crate::eth::types::primitives::test_accounts() {
                alloc.insert(
                    account.address,
                    GenesisAccount {
                        balance: account.balance,
                        code: account.bytecode,
                        nonce: account.nonce,
                        storage: BTreeMap::new(),
                    },
                );
            }
            alloc
        };
        #[cfg(not(feature = "dev"))]
        let alloc = BTreeMap::new();

        Self {
            config: ChainConfig { chainId: 2008 },
            nonce: MinerNonce::default(),
            timestamp: UnixTime::default(),
            extraData: Bytes::default(),
            gasLimit: Gas::default(),
            difficulty: Difficulty::default(),
            coinbase: Address::default(),
            alloc,
            number: BlockNumber::default(),
            gasUsed: Gas::default(),
            parentHash: Hash::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::GenesisConfig;

    #[test]
    fn loads_genesis_file_with_raw_hex_code() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("genesis.json");
        fs::write(
            &path,
            r#"{
                "config": {"chainId": 2008},
                "nonce": "0x0000000000000000",
                "timestamp": 0,
                "extraData": "0x",
                "gasLimit": "0x5f5e100",
                "difficulty": "0x0",
                "coinbase": "0x00000000000000000000000000000000000000ff",
                "alloc": {
                    "0xf39fd6e51aad88f6f4ce6ab8827279cfffb92266": {
                        "balance": "0xffffffffffffffff",
                        "nonce": "0x0",
                        "code": "0x6080604052600080fd",
                        "storage": {}
                    }
                },
                "number": "0x0",
                "gasUsed": "0x0",
                "parentHash": "0x0000000000000000000000000000000000000000000000000000000000000000"
            }"#,
        )
        .unwrap();

        let genesis = GenesisConfig::load(&path).unwrap();
        let account = genesis.alloc.values().next().unwrap();

        assert_eq!(
            account.code.as_ref().unwrap().original_byte_slice(),
            &[0x60, 0x80, 0x60, 0x40, 0x52, 0x60, 0x00, 0x80, 0xfd]
        );
    }
}
