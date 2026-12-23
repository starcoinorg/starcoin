// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::helper::to_toml;

#[test]
fn test_generate_and_load() -> Result<()> {
    for net in BuiltinNetworkID::networks() {
        let opt = StarcoinOpt {
            net: Some(net.into()),
            base_data_dir: Some(temp_dir().path().to_path_buf()),
            ..Default::default()
        };

        let config = NodeConfig::load_with_opt(&opt)?;
        let config2 = NodeConfig::load_with_opt(&opt)?;

        assert_eq!(
            to_toml(&config)?,
            to_toml(&config2)?,
            "test config for network {} fail.",
            net
        );
    }
    Ok(())
}

#[test]
fn test_custom_chain_genesis() -> Result<()> {
    let net = ChainNetworkID::from_str("test1:123")?;
    let temp_path = temp_dir();
    let opt = StarcoinOpt {
        net: Some(net),
        base_data_dir: Some(temp_path.path().to_path_buf()),
        genesis_config: Some(BuiltinNetworkID::Test.to_string()),
        ..StarcoinOpt::default()
    };
    let config = NodeConfig::load_with_opt(&opt)?;
    let config2 = NodeConfig::load_with_opt(&opt)?;
    assert_eq!(
        config, config2,
        "test config for network {:?} fail.",
        opt.net
    );
    Ok(())
}

#[test]
fn test_genesis_config_save_and_load() -> Result<()> {
    let mut genesis_config = BuiltinNetworkID::Test.genesis_config().clone();
    genesis_config.consensus_config.base_block_time_target = 10000000;
    let temp_path = temp_dir();
    let file_path = temp_path.path().join(G_GENESIS_CONFIG_FILE_NAME);
    genesis_config.save(file_path.as_path())?;
    let genesis_config2 = GenesisConfig::load(file_path.as_path())?;
    assert_eq!(genesis_config, genesis_config2);
    Ok(())
}

#[test]
fn test_api_quota_config() {
    let config = "1000/s".parse::<ApiQuotaConfig>().unwrap();
    assert_eq!(config.max_burst.get(), 1000u32);
    assert_eq!(config.duration, QuotaDuration::Second);
    assert_eq!("1000/s", config.to_string().as_str());
}

#[test]
fn test_example_config_compact() -> Result<()> {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    let example_dir = path.join("example");
    for net in BuiltinNetworkID::networks() {
        if net.is_dev() || net.is_test() || net.is_halley() || !net.genesis_config().is_ready() {
            continue;
        }
        let net = net.to_string();
        let args = vec![
            "starcoin",
            "-n",
            net.as_str(),
            "-d",
            example_dir.to_str().unwrap(),
            //Network
            "--seed",
            "/ip4/1.2.3.3/tcp/9840/p2p/QmRZ6ZwVzhJ6xpVV1CEve2RKiUzK4y2pSx3eg2cvQMsT4f,/ip4/1.2.3.4/tcp/9840/p2p/12D3KooWCfUex27aoqaKScponiLB4N4FWbgmbHYjVoRebGrQaRYk",
            "--node-name",
            "alice-node1",
            "--discover-local",
            "true",
            "--max-incoming-peers",
            "25",
            "--max-outgoing-peers",
            "75",
            //P2P
            "--p2prpc-default-global-api-quota",
            "2000/s",
            //HTTP
            "--http-apis",
            "safe",
            "--jsonrpc-default-global-api-quota",
            "2000/s",
            "--jsonrpc-custom-user-api-quota",
            "chain.info=100/s",
            "--jsonrpc-custom-user-api-quota",
            "chain.get_block_by_hash=100/s",
            //TCP
            "--tcp-apis",
            "safe",
            //Websocket
            "--websocket-apis",
            "pubsub",
            //IPC
            "--ipc-apis",
            "ipc",
            //Miner
            "--miner-thread",
            "3",
            //TXPool
            "--txpool-max-count",
            "8192",
            //Logger
            "--logger-max-backup",
            "100",
            //Metrics
            "--metrics-address",
            "127.0.0.1",
            //Storage
            "--rocksdb-max-open-files",
            "40960",
            //Vault
            "--vault-dir",
            "/data/my_starcoin_vault",
            //Stratum
            "--stratum-port",
            "8090",
            "--stratum-address",
            "127.0.0.1",
        ];
        let opt = StarcoinOpt::try_parse_from(args)?;
        let config = NodeConfig::load_with_opt(&opt)?;
        let config2 = NodeConfig::load_with_opt(&opt)?;
        assert_eq!(
            to_toml(&config)?,
            to_toml(&config2)?,
            "test config for network {} fail.",
            net
        );
    }
    Ok(())
}

#[test]
fn test_genesis_config_security() {
    for net in BuiltinNetworkID::networks() {
        if net.is_dev() || net.is_test() {
            continue;
        }
        let genesis_config = net.genesis_config().clone();
        // min_price_per_gas_unit must be great than 0
        assert!(
            genesis_config
                .vm_config
                .gas_schedule
                .gas_constants
                .min_price_per_gas_unit
                > 0
        );
        // maximum_number_of_gas_units must be less than base_block_gas_limit
        assert!(
            genesis_config
                .vm_config
                .gas_schedule
                .gas_constants
                .maximum_number_of_gas_units
                < genesis_config.consensus_config.base_block_gas_limit
        );
    }
}
#[test]
fn test_check_method_in_api_sets() {
    assert!(ApiSet::UnsafeContext.check_rpc_method("txpool.submit_transaction"));
    assert!(!ApiSet::UnsafeContext.check_rpc_method("account.unlock"));
    assert!(!ApiSet::UnsafeContext.check_rpc_method("unknown"));
    assert!(!ApiSet::UnsafeContext.check_rpc_method(""));
}

#[test]
fn test_blocked_senders_file_loading_and_redaction() -> Result<()> {
    use starcoin_types::account_address::AccountAddress;

    let temp_path = temp_dir();
    let list_path = temp_path.path().join("blocked.txt");
    let addr_hex = "0102030405060708090a0b0c0d0e0f10";
    std::fs::write(&list_path, format!("# test\n0x{}\n", addr_hex))?;

    let opt = StarcoinOpt::try_parse_from([
        "starcoin",
        "-n",
        "test",
        "-d",
        temp_path.path().to_str().unwrap(),
        "--blocked-senders-file",
        list_path.to_str().unwrap(),
    ])?;
    let config = NodeConfig::load_with_opt(&opt)?;
    let addr = AccountAddress::from_str(&format!("0x{}", addr_hex))?;
    assert_eq!(config.tx_pool.blocked_senders().len(), 1);
    assert!(config.tx_pool.blocked_senders().contains(&addr));

    let serialized_toml = to_toml(&config)?;
    let serialized_display = config.to_string();
    for text in [&serialized_toml, &serialized_display] {
        assert!(!text.contains(addr_hex));
        assert!(!text.contains("blocked_senders_file"));
        assert!(!text.contains("blocked.txt"));
    }

    // Missing file fails startup.
    let missing_path = temp_path.path().join("does-not-exist.txt");
    let missing_opt = StarcoinOpt::try_parse_from([
        "starcoin",
        "-n",
        "test",
        "-d",
        temp_path.path().to_str().unwrap(),
        "--blocked-senders-file",
        missing_path.to_str().unwrap(),
    ])?;
    assert!(NodeConfig::load_with_opt(&missing_opt).is_err());

    // Empty file fails startup.
    std::fs::write(&list_path, "# empty\n\n")?;
    assert!(NodeConfig::load_with_opt(&opt).is_err());

    // Malformed address fails startup.
    std::fs::write(&list_path, "0x1\n")?;
    assert!(NodeConfig::load_with_opt(&opt).is_err());

    Ok(())
}
