// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use starcoin_chain::ChainWriter;
use starcoin_config::{BuiltinNetworkID, ChainNetwork, ChainNetworkID};
use starcoin_consensus::Consensus;
use starcoin_crypto::hash::PlainCryptoHash;
use starcoin_crypto::keygen::KeyGen;
use starcoin_crypto::HashValue;
use starcoin_executor::execute_readonly_function;
use starcoin_open_block::dao_vote_guard::rejects_unstake_call;
use starcoin_state_api::ChainStateWriter;
use starcoin_transaction_builder::{encode_create_account_script_function, DEFAULT_MAX_GAS_AMOUNT};
use starcoin_types::account::{peer_to_peer_txn, Account, AccountData};
use starcoin_types::account_address::AccountAddress;
use starcoin_types::account_config::{
    association_address, core_code_address, genesis_address, stc_type_tag, STC_TOKEN_CODE_STR,
};
use starcoin_types::block_metadata::BlockMetadata;
use starcoin_types::identifier::Identifier;
use starcoin_types::language_storage::{ModuleId, StructTag, TypeTag};
use starcoin_types::publish_policy::{self, RefusedPayload};
use starcoin_types::transaction::{
    Module, Package, RawUserTransaction, ScriptFunction, SignedUserTransaction, Transaction,
    TransactionPayload, TransactionStatus,
};
use starcoin_vm_runtime::starcoin_vm::StarcoinVM;
use starcoin_vm_types::genesis_config::ChainId;
use starcoin_vm_types::vm_status::{KeptVMStatus, StatusCode};
use test_helper::dao::{
    execute_create_account, min_action_delay, on_chain_config_type_tag, quorum_vote,
    transaction_timeout_type_tag, vote_txn_timeout_script, voting_delay, voting_period,
};
use test_helper::executor::{
    blockmeta_execute, compile_modules_with_address, current_block_number, execute_and_apply,
    get_sequence_number, prepare_customized_genesis,
};

fn main_chain_network() -> ChainNetwork {
    let id: ChainNetworkID = "main_policy:1".parse().expect("custom main chain_id=1");
    assert!(id.chain_id().is_main());
    ChainNetwork::new(id, BuiltinNetworkID::Test.genesis_config().clone())
}

fn sign_user_txn(
    account: &Account,
    seq: u64,
    payload: TransactionPayload,
    gas_unit_price: u64,
    expiration_secs: u64,
    chain_id: ChainId,
) -> SignedUserTransaction {
    let raw = RawUserTransaction::new_with_default_gas_token(
        *account.address(),
        seq,
        payload,
        DEFAULT_MAX_GAS_AMOUNT,
        gas_unit_price,
        expiration_secs,
        chain_id,
    );
    account.sign_txn(raw)
}

fn script_fn(
    module: &str,
    func: &str,
    ty_args: Vec<TypeTag>,
    args: Vec<Vec<u8>>,
) -> TransactionPayload {
    TransactionPayload::ScriptFunction(ScriptFunction::new(
        ModuleId::new(core_code_address(), Identifier::new(module).unwrap()),
        Identifier::new(func).unwrap(),
        ty_args,
        args,
    ))
}

#[stest::test(timeout = 120)]
fn test_illegal_unstake_rejected_and_does_not_drop_following_txns() -> Result<()> {
    let net = main_chain_network();
    let mut chain = test_helper::gen_blockchain_for_test(&net)?;
    let attacker = Account::new();
    let bob = Account::new();
    let mut ts = net.time_service().now_millis() + 10_000;

    // Block 1: fund attacker and bob.
    {
        chain.time_service().adjust(ts);
        let assoc_seq = get_sequence_number(association_address(), chain.chain_state());
        let fund_a = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    attacker.address(),
                    attacker.auth_key(),
                    100_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let fund_b = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq + 1,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    bob.address(),
                    bob.auth_key(),
                    100_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let (tpl, ex) = chain.create_block_template(
            genesis_address(),
            None,
            vec![fund_a, fund_b],
            vec![],
            None,
        )?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }

    // Block 2: attacker creates a DAO proposal.
    ts += 10_000;
    {
        chain.time_service().adjust(ts);
        let propose_txn = sign_user_txn(
            &attacker,
            0,
            TransactionPayload::ScriptFunction(vote_txn_timeout_script(&net, 240)),
            1,
            ts / 1000 + 3600,
            net.chain_id(),
        );
        let (tpl, ex) = chain.create_block_template(
            genesis_address(),
            None,
            vec![propose_txn],
            vec![],
            None,
        )?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }
    let v_delay = voting_delay(chain.chain_state(), stc_type_tag());
    let v_period = voting_period(chain.chain_state(), stc_type_tag());
    let proposal_end_time = ts + v_delay + v_period;

    // Block 3: advance past voting_delay, attacker casts 1 STC vote.
    let action = on_chain_config_type_tag(transaction_timeout_type_tag());
    ts += v_delay + 10_000;
    {
        chain.time_service().adjust(ts);
        let cast_txn = sign_user_txn(
            &attacker,
            1,
            script_fn(
                "DaoVoteScripts",
                "cast_vote",
                vec![stc_type_tag(), action.clone()],
                vec![
                    bcs_ext::to_bytes(attacker.address())?,
                    bcs_ext::to_bytes(&0u64)?,
                    bcs_ext::to_bytes(&true)?,
                    bcs_ext::to_bytes(&1_000_000_000u128)?,
                ],
            ),
            1,
            ts / 1000 + 3600,
            net.chain_id(),
        );
        let (tpl, ex) =
            chain.create_block_template(genesis_address(), None, vec![cast_txn], vec![], None)?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }

    // Block 4: illegal unstake_vote<STC, u64> is rejected at txpool admission AND, even if fed
    // directly into create_block_template ahead of bob's transfer, bob's transfer is still mined.
    ts += 10_000;
    chain.time_service().adjust(ts);
    let illegal_unstake = sign_user_txn(
        &attacker,
        2,
        script_fn(
            "DaoVoteScripts",
            "unstake_vote",
            vec![stc_type_tag(), TypeTag::U64],
            vec![
                bcs_ext::to_bytes(attacker.address())?,
                bcs_ext::to_bytes(&0u64)?,
            ],
        ),
        10,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    let bob_transfer = peer_to_peer_txn(
        &bob,
        &bob,
        0,
        1_000_000u128,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert!(rejects_unstake_call(chain.chain_state(), &illegal_unstake)?);

    let (tpl, excluded) = chain.create_block_template(
        genesis_address(),
        None,
        vec![illegal_unstake.clone(), bob_transfer.clone()],
        vec![],
        None,
    )?;
    assert_eq!(excluded.discarded_txns.len(), 1);
    assert_eq!(excluded.discarded_txns[0].id(), illegal_unstake.id());
    assert!(excluded.untouched_txns.is_empty());
    assert_eq!(tpl.body.transactions.len(), 1);
    assert_eq!(tpl.body.transactions[0].id(), bob_transfer.id());
    let blk = chain
        .consensus()
        .create_block(tpl, chain.time_service().as_ref())?;
    chain.apply(blk)?;

    // Block 5: advance on-chain timestamp past voting end, then honest unstake_vote with the real
    // ActionT is admitted and mined.
    ts = proposal_end_time + 10_000;
    chain.time_service().adjust(ts);
    {
        let (tpl, _) =
            chain.create_block_template(genesis_address(), None, vec![], vec![], None)?;
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }
    ts += 10_000;
    chain.time_service().adjust(ts);
    let honest_unstake = sign_user_txn(
        &attacker,
        2,
        script_fn(
            "DaoVoteScripts",
            "unstake_vote",
            vec![stc_type_tag(), action],
            vec![
                bcs_ext::to_bytes(attacker.address())?,
                bcs_ext::to_bytes(&0u64)?,
            ],
        ),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert!(!rejects_unstake_call(chain.chain_state(), &honest_unstake)?);
    let (tpl, excluded) = chain.create_block_template(
        genesis_address(),
        None,
        vec![honest_unstake.clone()],
        vec![],
        None,
    )?;
    assert!(excluded.discarded_txns.is_empty());
    assert_eq!(tpl.body.transactions.len(), 1);
    assert_eq!(tpl.body.transactions[0].id(), honest_unstake.id());
    Ok(())
}

#[stest::test(timeout = 120)]
fn test_main_package_sender_auth_before_bytecode_and_owner_only_upgrade() -> Result<()> {
    let net = main_chain_network();
    let state = prepare_customized_genesis(&net);
    let swap_addr = AccountAddress::from_hex_literal("0x8c109349c6bd91411d6bc962e080c4a3")?;

    // Seed 0x8c10... with its real owner key.
    let (privkey, pubkey) = KeyGen::from_os_rng().generate_keypair();
    let swap_data = AccountData::with_keypair(
        privkey,
        pubkey,
        Some(swap_addr),
        100_000_000_000u128,
        STC_TOKEN_CODE_STR,
        0,
    );
    state.apply_write_set(swap_data.to_writeset())?;
    state.commit()?;
    let swap_owner = swap_data.account().clone();

    let mallory = Account::new();
    let day = 24 * 3600 * 1000u64;
    let mut number = current_block_number(&state) + 1;
    let mut ts = net.time_service().now_millis() + day;
    execute_create_account(&state, &net, &mallory, 400_000_000_000u128, number, ts)?;

    // 1. 0-STC stranger sending a package addressed to 0x8c10... is refused by publish_policy.
    let stranger = Account::new();
    let v1_mods = compile_modules_with_address(
        swap_addr,
        r#"
        module 0x8c109349c6bd91411d6bc962e080c4a3::Probe {
            public fun ver(): u64 { 1 }
        }
        "#,
    );
    let pkg_v1 = Package::new(v1_mods, None)?;
    let stranger_pkg_txn = sign_user_txn(
        &stranger,
        0,
        TransactionPayload::Package(pkg_v1.clone()),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        publish_policy::check_payload(
            net.chain_id(),
            stranger_pkg_txn.sender(),
            stranger_pkg_txn.payload(),
        ),
        Err(RefusedPayload::Package(swap_addr))
    );

    // 2. Spoofing sender = 0x8c10... with a wrong keypair and garbage undecodable module bytes
    //    fails in run_prologue with INVALID_AUTH_KEY before CompiledModule::deserialize runs.
    let mut bogus_pkg_bytes = bcs_ext::to_bytes(&swap_addr)?;
    // Vec<Module> of length 1 containing 32 bytes of 0xff (invalid Move bytecode), init_script = None.
    bogus_pkg_bytes.extend(bcs_ext::to_bytes(&vec![Module::new(vec![0xff; 32])])?);
    bogus_pkg_bytes.extend(bcs_ext::to_bytes(&Option::<ScriptFunction>::None)?);
    let bogus_pkg: Package = bcs_ext::from_bytes(&bogus_pkg_bytes)?;
    let spoofed_raw = RawUserTransaction::new_with_default_gas_token(
        swap_addr,
        0,
        TransactionPayload::Package(bogus_pkg),
        DEFAULT_MAX_GAS_AMOUNT,
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    let spoofed_txn = stranger.sign_txn(spoofed_raw);
    let vm_err = StarcoinVM::new(None)
        .verify_transaction(&state, spoofed_txn)
        .expect("spoofed sender must be rejected");
    assert_eq!(vm_err.status_code(), StatusCode::INVALID_AUTH_KEY);

    // 3. Real owner publishes v1, switches to STRATEGY_TWO_PHASE, and submits UpgradePlanV2 for v2.
    let t_v1 = sign_user_txn(
        &swap_owner,
        0,
        TransactionPayload::Package(pkg_v1),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        publish_policy::check_payload(net.chain_id(), t_v1.sender(), t_v1.payload()),
        Ok(())
    );
    assert_eq!(
        execute_and_apply(&state, Transaction::UserTransaction(t_v1)).status(),
        &TransactionStatus::Keep(KeptVMStatus::Executed)
    );

    let t_strat = sign_user_txn(
        &swap_owner,
        1,
        script_fn(
            "ModuleUpgradeScripts",
            "update_module_upgrade_strategy",
            vec![],
            vec![bcs_ext::to_bytes(&1u8)?],
        ),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        execute_and_apply(&state, Transaction::UserTransaction(t_strat)).status(),
        &TransactionStatus::Keep(KeptVMStatus::Executed)
    );

    let v2_mods = compile_modules_with_address(
        swap_addr,
        r#"
        module 0x8c109349c6bd91411d6bc962e080c4a3::Probe {
            public fun ver(): u64 { 2 }
        }
        "#,
    );
    let pkg_v2 = Package::new(v2_mods, None)?;
    let pkg_v2_hash = pkg_v2.crypto_hash();
    let t_plan = sign_user_txn(
        &swap_owner,
        2,
        script_fn(
            "ModuleUpgradeScripts",
            "submit_upgrade_plan",
            vec![],
            vec![
                bcs_ext::to_bytes(&pkg_v2_hash.to_vec())?,
                bcs_ext::to_bytes(&2u64)?,
                bcs_ext::to_bytes(&false)?,
            ],
        ),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        execute_and_apply(&state, Transaction::UserTransaction(t_plan)).status(),
        &TransactionStatus::Keep(KeptVMStatus::Executed)
    );

    number += 1;
    ts += 2 * day;
    blockmeta_execute(
        &state,
        BlockMetadata::new(
            HashValue::zero(),
            ts,
            *mallory.address(),
            Some(mallory.auth_key()),
            0,
            number,
            net.chain_id(),
            0,
        ),
    )?;

    // Third-party mallory is refused by publish_policy on Main.
    let mallory_upgrade = sign_user_txn(
        &mallory,
        0,
        TransactionPayload::Package(pkg_v2.clone()),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        publish_policy::check_payload(
            net.chain_id(),
            mallory_upgrade.sender(),
            mallory_upgrade.payload(),
        ),
        Err(RefusedPayload::Package(swap_addr))
    );

    // Legitimate owner 0x8c10... still succeeds.
    let owner_upgrade = sign_user_txn(
        &swap_owner,
        3,
        TransactionPayload::Package(pkg_v2),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        publish_policy::check_payload(
            net.chain_id(),
            owner_upgrade.sender(),
            owner_upgrade.payload(),
        ),
        Ok(())
    );
    assert_eq!(
        execute_and_apply(&state, Transaction::UserTransaction(owner_upgrade)).status(),
        &TransactionStatus::Keep(KeptVMStatus::Executed)
    );
    let mut ver_ret = execute_readonly_function(
        &state,
        &ModuleId::new(swap_addr, Identifier::new("Probe")?),
        &Identifier::new("ver")?,
        vec![],
        vec![],
        None,
    )?;
    let ver: u64 = bcs_ext::from_bytes(&ver_ret.pop().unwrap())?;
    assert_eq!(ver, 2);
    Ok(())
}

#[stest::test(timeout = 120)]
fn test_main_blocks_stc_dao_treasury_queue_and_execution() -> Result<()> {
    let net = main_chain_network();
    let mut chain = test_helper::gen_blockchain_for_test(&net)?;
    let proposer = Account::new();
    let voter = Account::new();
    let quorum = quorum_vote(chain.chain_state(), stc_type_tag());
    let v_delay = voting_delay(chain.chain_state(), stc_type_tag());
    let v_period = voting_period(chain.chain_state(), stc_type_tag());
    let a_delay = min_action_delay(chain.chain_state(), stc_type_tag());
    let mut ts = net.time_service().now_millis() + 10_000;

    // Block 1: fund proposer and voter.
    {
        chain.time_service().adjust(ts);
        let assoc_seq = get_sequence_number(association_address(), chain.chain_state());
        let fund_p = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    proposer.address(),
                    proposer.auth_key(),
                    10_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let fund_v = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq + 1,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    voter.address(),
                    voter.auth_key(),
                    quorum + 10_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let (tpl, ex) = chain.create_block_template(
            genesis_address(),
            None,
            vec![fund_p, fund_v],
            vec![],
            None,
        )?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }

    let withdraw_action = TypeTag::Struct(Box::new(StructTag {
        address: genesis_address(),
        module: Identifier::new("TreasuryWithdrawDaoProposal")?,
        name: Identifier::new("WithdrawToken")?,
        type_params: vec![],
    }));

    // Block 2: propose Treasury withdrawal.
    ts += 10_000;
    {
        chain.time_service().adjust(ts);
        let prop_txn = sign_user_txn(
            &proposer,
            0,
            script_fn(
                "TreasuryScripts",
                "propose_withdraw",
                vec![stc_type_tag()],
                vec![
                    bcs_ext::to_bytes(proposer.address())?,
                    bcs_ext::to_bytes(&quorum)?,
                    bcs_ext::to_bytes(&1u64)?,
                    bcs_ext::to_bytes(&a_delay)?,
                ],
            ),
            1,
            ts / 1000 + 3600,
            net.chain_id(),
        );
        let (tpl, ex) =
            chain.create_block_template(genesis_address(), None, vec![prop_txn], vec![], None)?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }
    let proposal_end_time = ts + v_delay + v_period;

    // Block 3: voter passes quorum on the proposal.
    ts += v_delay + 10_000;
    {
        chain.time_service().adjust(ts);
        let vote_txn = sign_user_txn(
            &voter,
            0,
            script_fn(
                "DaoVoteScripts",
                "cast_vote",
                vec![stc_type_tag(), withdraw_action.clone()],
                vec![
                    bcs_ext::to_bytes(proposer.address())?,
                    bcs_ext::to_bytes(&0u64)?,
                    bcs_ext::to_bytes(&true)?,
                    bcs_ext::to_bytes(&quorum)?,
                ],
            ),
            1,
            ts / 1000 + 3600,
            net.chain_id(),
        );
        let (tpl, ex) =
            chain.create_block_template(genesis_address(), None, vec![vote_txn], vec![], None)?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }

    // Block 4: proposal is AGREED, but queue_proposal_action AND execute_withdraw_proposal are
    // refused by publish_policy and discarded by create_block_template on Main.
    ts = proposal_end_time + 10_000;
    chain.time_service().adjust(ts);
    let queue_txn = sign_user_txn(
        &proposer,
        1,
        script_fn(
            "Dao",
            "queue_proposal_action",
            vec![stc_type_tag(), withdraw_action],
            vec![
                bcs_ext::to_bytes(proposer.address())?,
                bcs_ext::to_bytes(&0u64)?,
            ],
        ),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    let exec_txn = sign_user_txn(
        &proposer,
        1,
        script_fn(
            "TreasuryScripts",
            "execute_withdraw_proposal",
            vec![stc_type_tag()],
            vec![
                bcs_ext::to_bytes(proposer.address())?,
                bcs_ext::to_bytes(&0u64)?,
            ],
        ),
        1,
        ts / 1000 + 3600,
        net.chain_id(),
    );
    assert_eq!(
        publish_policy::check_payload(net.chain_id(), queue_txn.sender(), queue_txn.payload()),
        Err(RefusedPayload::DaoAction)
    );
    assert_eq!(
        publish_policy::check_payload(net.chain_id(), exec_txn.sender(), exec_txn.payload()),
        Err(RefusedPayload::DaoAction)
    );

    let (tpl, excluded) = chain.create_block_template(
        genesis_address(),
        None,
        vec![queue_txn, exec_txn],
        vec![],
        None,
    )?;
    assert_eq!(excluded.discarded_txns.len(), 2);
    assert!(tpl.body.transactions.is_empty());
    Ok(())
}

#[stest::test(timeout = 120)]
fn test_opened_block_blocked_senders_is_non_consensus_and_allows_inbound() -> Result<()> {
    use starcoin_chain::ChainReader;
    use starcoin_open_block::OpenedBlock;
    use starcoin_types::publish_policy::BlockedSenders;

    let net = main_chain_network();
    let mut chain = test_helper::gen_blockchain_for_test(&net)?;
    let blocked = Account::new();
    let alice = Account::new();
    let mut ts = net.time_service().now_millis() + 10_000;

    // Block 1: fund blocked and alice.
    {
        chain.time_service().adjust(ts);
        let assoc_seq = get_sequence_number(association_address(), chain.chain_state());
        let fund_blocked = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    blocked.address(),
                    blocked.auth_key(),
                    100_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let fund_alice = net.genesis_config().sign_with_association(
            RawUserTransaction::new_with_default_gas_token(
                association_address(),
                assoc_seq + 1,
                TransactionPayload::ScriptFunction(encode_create_account_script_function(
                    net.stdlib_version(),
                    stc_type_tag(),
                    alice.address(),
                    alice.auth_key(),
                    100_000_000_000u128,
                )),
                DEFAULT_MAX_GAS_AMOUNT,
                1,
                ts / 1000 + 3600,
                net.chain_id(),
            ),
        )?;
        let (tpl, ex) = chain.create_block_template(
            genesis_address(),
            None,
            vec![fund_blocked, fund_alice],
            vec![],
            None,
        )?;
        assert!(ex.discarded_txns.is_empty());
        let blk = chain
            .consensus()
            .create_block(tpl, chain.time_service().as_ref())?;
        chain.apply(blk)?;
    }

    // Build a block template with OpenedBlock::with_blocked_senders: outbound from `blocked`
    // is discarded, while inbound transfer from `alice` to `blocked` is kept and executed.
    ts += 10_000;
    chain.time_service().adjust(ts);
    let outbound = peer_to_peer_txn(&blocked, &alice, 0, 1_000, ts / 1000 + 3600, net.chain_id());
    let inbound = peer_to_peer_txn(&alice, &blocked, 0, 2_000, ts / 1000 + 3600, net.chain_id());
    let epoch = chain.epoch();
    let strategy = epoch.strategy();
    let difficulty = strategy.calculate_next_difficulty(&chain)?;
    let mut opened = OpenedBlock::new(
        chain.get_storage(),
        chain.current_header(),
        epoch.block_gas_limit(),
        genesis_address(),
        ts,
        vec![],
        difficulty,
        strategy,
        None,
    )?
    .with_blocked_senders(BlockedSenders::from_addresses([*blocked.address()]));
    let excluded = opened.push_txns(vec![outbound.clone(), inbound.clone()])?;
    assert_eq!(excluded.discarded_txns.len(), 1);
    assert_eq!(excluded.discarded_txns[0].id(), outbound.id());
    assert!(excluded.untouched_txns.is_empty());
    assert_eq!(opened.included_user_txns().len(), 1);
    assert_eq!(opened.included_user_txns()[0].id(), inbound.id());

    // Non-consensus check: a block containing `outbound` (built without blocked_senders)
    // still applies cleanly on the chain.
    let (tpl, ex) =
        chain.create_block_template(genesis_address(), None, vec![outbound], vec![], None)?;
    assert!(ex.discarded_txns.is_empty());
    assert_eq!(tpl.body.transactions.len(), 1);
    let blk = chain
        .consensus()
        .create_block(tpl, chain.time_service().as_ref())?;
    chain.apply(blk)?;
    Ok(())
}
