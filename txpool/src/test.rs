// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::pool::AccountSeqNumberClient;
use crate::TxStatus;
use anyhow::Result;
use network_api::messages::{PeerTransactionsMessage, TransactionsMessage};
use network_api::PeerId;
use parking_lot::RwLock;
use starcoin_config::{MetricsConfig, NodeConfig};
use starcoin_crypto::keygen::KeyGen;
// use starcoin_executor::{
//     create_signed_txn_with_association_account, encode_transfer_script_function,
//     DEFAULT_EXPIRATION_TIME, DEFAULT_MAX_GAS_AMOUNT,
// };
use starcoin_open_block::OpenedBlock;
use starcoin_state_api::ChainStateWriter;
use starcoin_statedb::ChainStateDB;
use starcoin_storage::BlockStore;
use starcoin_txpool_api::{TxPoolSyncService, TxnStatusFullEvent};
use starcoin_types::{
    account_address::{self, AccountAddress},
    account_config,
    transaction::{SignedUserTransaction, Transaction, TransactionPayload},
    U256,
};
use std::time::Duration;
use std::{collections::HashMap, sync::Arc};
use tokio::time::sleep;

#[derive(Clone, Debug)]
struct MockNonceClient {
    cache: Arc<RwLock<HashMap<AccountAddress, u64>>>,
}

impl Default for MockNonceClient {
    fn default() -> Self {
        Self {
            cache: Arc::new(RwLock::new(HashMap::new())),
        }
    }
}

impl AccountSeqNumberClient for MockNonceClient {
    fn account_seq_number(&self, address: &AccountAddress) -> u64 {
        let cached = self.cache.read().get(address).cloned();
        match cached {
            Some(v) => v,
            None => {
                self.cache.write().insert(*address, 0);
                0
            }
        }
    }
}

#[stest::test]
async fn test_txn_expire() -> Result<()> {
    let (txpool_service, _storage, config, _, _) = test_helper::start_txpool().await;
    let txn = generate_txn(config, 0);
    txpool_service.add_txns(vec![txn]).pop().unwrap()?;
    let pendings = txpool_service.get_pending_txns(None, Some(0));
    assert_eq!(pendings.len(), 1);

    let pendings = txpool_service.get_pending_txns(None, Some(2));
    assert_eq!(pendings.len(), 0);

    Ok(())
}

#[stest::test]
async fn test_tx_pool() -> Result<()> {
    let (txpool_service, _storage, config, _, _) = test_helper::start_txpool().await;
    let (_private_key, public_key) = KeyGen::from_os_rng().generate_keypair();
    let account_address = account_address::from_public_key(&public_key);
    let txn = starcoin_transaction_builder::build_transfer_from_association(
        account_address,
        0,
        10000,
        1,
        config.net(),
    );
    let txn = txn.as_signed_user_txn()?.clone();
    let txn_hash = txn.id();
    let mut result = txpool_service.add_txns(vec![txn]);
    assert!(result.pop().unwrap().is_ok());
    let mut pending_txns = txpool_service.get_pending_txns(Some(10), Some(0));
    assert_eq!(pending_txns.pop().unwrap().id(), txn_hash);

    let next_sequence_number =
        txpool_service.next_sequence_number(account_config::association_address());
    assert_eq!(next_sequence_number, Some(1));
    Ok(())
}

#[stest::test]
async fn test_rejects_deeply_nested_type_args() -> Result<()> {
    use starcoin_types::transaction::{ScriptFunction, TransactionError, TransactionPayload};
    use starcoin_vm_types::language_storage::{ModuleId, TypeTag};
    let (txpool_service, _storage, config, _, _) = test_helper::start_txpool().await;
    let mut deep = TypeTag::U8;
    for _ in 0..(starcoin_vm_types::parser::MAX_TYPE_TAG_NESTING + 1) {
        deep = TypeTag::Vector(Box::new(deep));
    }
    let payload = TransactionPayload::ScriptFunction(ScriptFunction::new(
        ModuleId::new(
            account_config::core_code_address(),
            starcoin_vm_types::identifier::Identifier::new("TransferScripts").unwrap(),
        ),
        starcoin_vm_types::identifier::Identifier::new("peer_to_peer_v2").unwrap(),
        vec![deep],
        vec![],
    ));
    let txn = starcoin_transaction_builder::create_signed_txn_with_association_account(
        payload,
        0,
        10_000_000,
        1,
        u64::MAX / 2,
        config.net(),
    );
    let result = txpool_service.add_txns(vec![txn]).pop().unwrap();
    assert!(
        matches!(result, Err(TransactionError::TypeArgsTooDeep { .. })),
        "{:?}",
        result
    );
    Ok(())
}

#[stest::test]
async fn test_subscribe_txns() {
    let (pool, ..) = test_helper::start_txpool().await;
    let _ = pool.subscribe_txns();
}

#[stest::test(timeout = 200)]
async fn test_pool_pending() -> Result<()> {
    let pool_size = 5;
    let expect_reject = 3;
    let (txpool_service, _storage, node_config, _, _) =
        test_helper::start_txpool_with_size(pool_size).await;
    let metrics_config: &MetricsConfig = &node_config.metrics;

    let txn_vec = (0..pool_size + expect_reject)
        .into_iter()
        .map(|index| generate_txn(node_config.clone(), index))
        .collect::<Vec<_>>();

    let _ = txpool_service.add_txns(txn_vec.clone());
    sleep(Duration::from_millis(200)).await;

    let txn_count_metric = metrics_config
        .get_metric("txpool_status", Some(("name", "count")))
        .unwrap()
        .pop()
        .unwrap();
    let txn_count_metric_value = txn_count_metric.get_gauge().get_value();
    assert_eq!(
        pool_size, txn_count_metric_value as u64,
        "expect {} txn in pool, but got: {}",
        pool_size, txn_count_metric_value
    );

    let txn_added_event_metric = metrics_config
        .get_metric("txpool_txn_event_total", Some(("type", "added")))
        .unwrap()
        .pop()
        .unwrap();
    let txn_added_event_metric_value = txn_added_event_metric.get_counter().get_value();
    assert_eq!(
        pool_size, txn_added_event_metric_value as u64,
        "expect {} added events, but got: {}",
        pool_size, txn_added_event_metric_value
    );

    let txn_rejected_event_metric = metrics_config
        .get_metric("txpool_txn_event_total", Some(("type", "rejected")))
        .unwrap()
        .pop()
        .unwrap();
    let txn_rejected_event_metric_value = txn_rejected_event_metric.get_counter().get_value();
    assert_eq!(
        expect_reject, txn_rejected_event_metric_value as u64,
        "expect {} rejected events, but got: {}",
        expect_reject, txn_rejected_event_metric_value
    );

    let txn_vec = (pool_size..(pool_size + expect_reject))
        .into_iter()
        .map(|index| generate_txn(node_config.clone(), index))
        .collect::<Vec<_>>();

    let _ = txpool_service.add_txns(txn_vec.clone());
    let pending = txpool_service.get_pending_txns(Some(pool_size), None);
    assert!(!pending.is_empty());

    sleep(Duration::from_millis(200)).await;

    let txn_rejected_event_metric = metrics_config
        .get_metric("txpool_txn_event_total", Some(("type", "rejected")))
        .unwrap()
        .pop()
        .unwrap();
    let txn_rejected_event_metric_value = txn_rejected_event_metric.get_counter().get_value();
    assert_eq!(
        expect_reject * 2,
        txn_rejected_event_metric_value as u64,
        "expect {} rejected events, but got: {}",
        expect_reject * 2,
        txn_rejected_event_metric_value
    );

    Ok(())
}

#[stest::test]
async fn test_rollback() -> Result<()> {
    let (pool, storage, config, _, _) = test_helper::start_txpool().await;
    let start_timestamp = 0;
    let retracted_txn = {
        let (_private_key, public_key) = KeyGen::from_os_rng().generate_keypair();
        let account_address = account_address::from_public_key(&public_key);
        let txn = starcoin_transaction_builder::build_transfer_from_association(
            account_address,
            0,
            10000,
            start_timestamp + starcoin_transaction_builder::DEFAULT_EXPIRATION_TIME,
            config.net(),
        );
        txn.as_signed_user_txn()?.clone()
    };
    let _ = pool.add_txns(vec![retracted_txn.clone()]);

    let enacted_txn = {
        let (_private_key, public_key) = KeyGen::from_os_rng().generate_keypair();
        let account_address = account_address::from_public_key(&public_key);
        let txn = starcoin_transaction_builder::build_transfer_from_association(
            account_address,
            0,
            20000,
            start_timestamp + starcoin_transaction_builder::DEFAULT_EXPIRATION_TIME,
            config.net(),
        );
        txn.as_signed_user_txn()?.clone()
    };

    let pack_txn_to_block = |txn: SignedUserTransaction| {
        let (_private_key, public_key) = KeyGen::from_os_rng().generate_keypair();
        let account_address = account_address::from_public_key(&public_key);
        let storage = storage.clone();
        let main = storage.get_startup_info()?.unwrap().main;
        let block_header = storage.get_block_header_by_hash(main)?.unwrap();

        let mut open_block = OpenedBlock::new(
            storage,
            block_header,
            u64::MAX,
            account_address,
            (start_timestamp + 60 * 10) * 1000,
            vec![],
            U256::from(1024u64),
            config.net().genesis_config().consensus(),
            None,
        )?;
        let excluded_txns = open_block.push_txns(vec![txn])?;
        assert_eq!(excluded_txns.discarded_txns.len(), 0);
        assert_eq!(excluded_txns.untouched_txns.len(), 0);

        let block_template = open_block.finalize()?;
        let block =
            block_template.into_block(0, starcoin_types::block::BlockHeaderExtra::new([0u8; 4]));
        Ok::<_, anyhow::Error>(block)
    };

    let retracted_block = pack_txn_to_block(retracted_txn)?;
    let enacted_block = pack_txn_to_block(enacted_txn)?;

    // flush the state, to make txpool happy
    {
        let main = storage.get_startup_info()?.unwrap().main;
        let block_header = storage.get_block_header_by_hash(main)?.unwrap();
        let chain_state = ChainStateDB::new(storage.clone(), Some(block_header.state_root()));
        let mut txns: Vec<_> = enacted_block
            .transactions()
            .iter()
            .map(|t| Transaction::UserTransaction(t.clone()))
            .collect();
        let parent_block_header = storage
            .get_block_header_by_hash(enacted_block.header().parent_hash())
            .unwrap()
            .unwrap();
        txns.insert(
            0,
            Transaction::BlockMetadata(enacted_block.to_metadata(parent_block_header.gas_used())),
        );
        let root = starcoin_executor::block_execute(&chain_state, txns, u64::MAX, None)?.state_root;

        assert_eq!(root, enacted_block.header().state_root());
        chain_state.flush()?;
    }
    pool.chain_new_block(vec![enacted_block], vec![retracted_block])
        .unwrap();
    let txns = pool.get_pending_txns(Some(100), Some(start_timestamp + 60 * 10));
    assert_eq!(txns.len(), 0);
    Ok(())
}

#[stest::test(timeout = 480)]
async fn test_txpool_actor_service() {
    let (_txpool_service, _storage, config, tx_pool_actor, _registry) =
        test_helper::start_txpool().await;
    let txn = generate_txn(config, 0);

    tx_pool_actor
        .notify(PeerTransactionsMessage::new(
            PeerId::random(),
            TransactionsMessage::new(vec![txn.clone()]),
        ))
        .unwrap();

    sleep(Duration::from_millis(200)).await;
    tx_pool_actor
        .notify(Into::<TxnStatusFullEvent>::into(vec![(
            txn.id(),
            TxStatus::Added,
        )]))
        .unwrap();

    sleep(Duration::from_millis(300)).await;
}

fn generate_txn(config: Arc<NodeConfig>, seq: u64) -> SignedUserTransaction {
    let (_private_key, public_key) = KeyGen::from_os_rng().generate_keypair();
    let account_address = account_address::from_public_key(&public_key);
    let txn = starcoin_transaction_builder::create_signed_txn_with_association_account(
        TransactionPayload::ScriptFunction(
            starcoin_transaction_builder::encode_transfer_script_function(account_address, 10000),
        ),
        seq,
        starcoin_transaction_builder::DEFAULT_MAX_GAS_AMOUNT,
        1,
        2,
        config.net(),
    );
    txn
}

#[stest::test]
async fn test_blocked_senders_checked_after_signature_and_allows_inbound() -> Result<()> {
    use starcoin_types::publish_policy::BlockedSenders;
    use starcoin_types::transaction::{CallError, RawUserTransaction, TransactionError};
    use starcoin_vm_types::vm_status::{StatusCode, VMStatus};

    let (_pool, storage, base_config, _, _) = test_helper::start_txpool().await;
    let main = storage.get_startup_info()?.unwrap().main;
    let chain_header = storage.get_block_header_by_hash(main)?.unwrap();
    let assoc = account_config::association_address();
    let mut blocked_config = (*base_config).clone();
    blocked_config
        .tx_pool
        .set_blocked_senders(BlockedSenders::from_addresses([assoc]));
    let blocked_pool =
        crate::TxPoolService::new(Arc::new(blocked_config), storage, chain_header, None);

    let (_other_priv, other_pub) = KeyGen::from_os_rng().generate_keypair();
    let other_addr = account_address::from_public_key(&other_pub);

    // 1. Validly signed txn from blocked sender is rejected with SENDING_ACCOUNT_FROZEN.
    let valid_from_blocked = starcoin_transaction_builder::build_transfer_from_association(
        other_addr,
        0,
        10_000,
        100,
        base_config.net(),
    )
    .as_signed_user_txn()?
    .clone();
    let res = blocked_pool
        .add_txns(vec![valid_from_blocked])
        .pop()
        .unwrap();
    assert_eq!(
        res,
        Err(TransactionError::CallErr(CallError::ExecutionError(
            VMStatus::Error(StatusCode::SENDING_ACCOUNT_FROZEN)
        )))
    );

    // 2. Forged-keypair txn claiming the blocked sender returns INVALID_AUTH_KEY
    // (does not leak blocked status to unauthenticated callers).
    let raw = RawUserTransaction::new_with_default_gas_token(
        assoc,
        0,
        TransactionPayload::ScriptFunction(
            starcoin_transaction_builder::encode_transfer_script_function(other_addr, 10_000),
        ),
        starcoin_transaction_builder::DEFAULT_MAX_GAS_AMOUNT,
        1,
        100,
        base_config.net().chain_id(),
    );
    let (wrong_priv, wrong_pub) = KeyGen::from_os_rng().generate_keypair();
    let forged = raw.sign(&wrong_priv, wrong_pub)?.into_inner();
    let forged_res = blocked_pool.add_txns(vec![forged]).pop().unwrap();
    assert_eq!(
        forged_res,
        Err(TransactionError::CallErr(CallError::ExecutionError(
            VMStatus::Error(StatusCode::INVALID_AUTH_KEY)
        )))
    );

    // 3. Inbound transfer to a blocked sender from another account is still allowed.
    let (_blocked_priv, blocked_pub) = KeyGen::from_os_rng().generate_keypair();
    let blocked_target = account_address::from_public_key(&blocked_pub);
    let mut target_config = (*base_config).clone();
    target_config
        .tx_pool
        .set_blocked_senders(BlockedSenders::from_addresses([blocked_target]));
    let main = blocked_pool.get_store().get_startup_info()?.unwrap().main;
    let header = blocked_pool
        .get_store()
        .get_block_header_by_hash(main)?
        .unwrap();
    let target_pool = crate::TxPoolService::new(
        Arc::new(target_config),
        blocked_pool.get_store(),
        header,
        None,
    );
    let inbound = starcoin_transaction_builder::build_transfer_from_association(
        blocked_target,
        0,
        10_000,
        100,
        base_config.net(),
    )
    .as_signed_user_txn()?
    .clone();
    assert!(target_pool.add_txns(vec![inbound]).pop().unwrap().is_ok());

    Ok(())
}
