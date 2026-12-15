// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

//! Which txns Main nodes accept and put in blocks.
//!
//! On Main, a node refuses:
//! - `Script` payloads;
//! - `Package` payloads, except packages that a listed project account publishes to its own
//!   address (`sender == package_address`);
//! - `0x1` DAO queue and execution entry calls for `STC` governance and `0x1` on-chain configs.
//!
//! Other entry-function calls are unaffected, and the framework at `0x1` keeps its height-gated
//! force-upgrade path. This is node policy, not a consensus rule: Main blocks are built only under
//! our block permits, so a txn our nodes refuse does not reach a Main block. Other networks are
//! unaffected.

use crate::account_address::AccountAddress;
use crate::account_config::stc_type_tag;
use crate::genesis_config::ChainId;
use crate::transaction::{ScriptFunction, TransactionPayload};

/// Project accounts that still publish and upgrade their own packages on Main.
pub const MAIN_PACKAGE_PUBLISHERS: [AccountAddress; 2] = [
    // Native bridge (USDT).
    AccountAddress::new([
        0x88, 0xd4, 0xdb, 0x86, 0x60, 0xb9, 0xa4, 0xc5, 0xd9, 0x1b, 0x8d, 0x0b, 0x40, 0xc5, 0x78,
        0xe2,
    ]),
    // Starswap.
    AccountAddress::new([
        0x8c, 0x10, 0x93, 0x49, 0xc6, 0xbd, 0x91, 0x41, 0x1d, 0x6b, 0xc9, 0x62, 0xe0, 0x80, 0xc4,
        0xa3,
    ]),
];

/// Why a Main node refuses a txn's payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusedPayload {
    Script,
    Package(AccountAddress),
    DaoAction,
}

fn is_refused_main_dao_call(sf: &ScriptFunction) -> bool {
    if *sf.module().address() != AccountAddress::ONE {
        return false;
    }
    let is_stc_or_untyped = || {
        sf.ty_args()
            .first()
            .map_or(true, |ty| ty == &stc_type_tag())
    };
    match (sf.module().name().as_str(), sf.function().as_str()) {
        ("Dao", "queue_proposal_action") => is_stc_or_untyped(),
        ("TreasuryScripts", "execute_withdraw_proposal") => is_stc_or_untyped(),
        (
            "OnChainConfigScripts",
            "execute_on_chain_config_proposal" | "execute_on_chain_config_proposal_v2",
        ) => true,
        ("ModifyDaoConfigProposal", "execute") => is_stc_or_untyped(),
        (
            "ModuleUpgradeScripts",
            "submit_module_upgrade_plan" | "execute_module_upgrade_plan_propose",
        ) => is_stc_or_untyped(),
        _ => false,
    }
}

/// `Err` when a node on `chain_id` must neither accept nor include a txn from `sender` with
/// this payload.
pub fn check_payload(
    chain_id: ChainId,
    sender: AccountAddress,
    payload: &TransactionPayload,
) -> Result<(), RefusedPayload> {
    if !chain_id.is_main() {
        return Ok(());
    }
    match payload {
        TransactionPayload::ScriptFunction(sf) => {
            if is_refused_main_dao_call(sf) {
                Err(RefusedPayload::DaoAction)
            } else {
                Ok(())
            }
        }
        TransactionPayload::Script(_) => Err(RefusedPayload::Script),
        TransactionPayload::Package(p) => {
            let address = p.package_address();
            if sender == address && MAIN_PACKAGE_PUBLISHERS.contains(&address) {
                Ok(())
            } else {
                Err(RefusedPayload::Package(address))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identifier::Identifier;
    use crate::language_storage::{ModuleId, StructTag, TypeTag};
    use crate::transaction::{Module, Package, Script, ScriptFunction};
    use std::str::FromStr;

    fn package_at(address: AccountAddress) -> TransactionPayload {
        // A minimal module header naming `address`, enough for Package to read its address.
        let module = starcoin_vm_types::file_format::empty_module();
        let mut module = module;
        module.address_identifiers[0] = address;
        let mut code = vec![];
        module.serialize(&mut code).unwrap();
        TransactionPayload::Package(Package::new_with_module(Module::new(code)).unwrap())
    }

    fn entry_call(
        addr: AccountAddress,
        module: &str,
        func: &str,
        ty_args: Vec<TypeTag>,
    ) -> TransactionPayload {
        TransactionPayload::ScriptFunction(ScriptFunction::new(
            ModuleId::new(addr, Identifier::new(module).unwrap()),
            Identifier::new(func).unwrap(),
            ty_args,
            vec![],
        ))
    }

    #[test]
    fn main_refuses_scripts_and_unlisted_packages() {
        let main = ChainId::new(1);
        let other = AccountAddress::from_str("0x2").unwrap();
        let call = entry_call(AccountAddress::ONE, "M", "f", vec![]);
        assert_eq!(check_payload(main, other, &call), Ok(()));
        let script = TransactionPayload::Script(Script::new(vec![1, 2, 3], vec![], vec![]));
        assert_eq!(
            check_payload(main, other, &script),
            Err(RefusedPayload::Script)
        );
        assert_eq!(
            check_payload(main, other, &package_at(other)),
            Err(RefusedPayload::Package(other))
        );
        for listed in MAIN_PACKAGE_PUBLISHERS {
            assert_eq!(check_payload(main, listed, &package_at(listed)), Ok(()));
            assert_eq!(
                check_payload(main, other, &package_at(listed)),
                Err(RefusedPayload::Package(listed))
            );
        }
        assert_eq!(
            check_payload(main, AccountAddress::ONE, &package_at(AccountAddress::ONE)),
            Err(RefusedPayload::Package(AccountAddress::ONE))
        );
    }

    #[test]
    fn main_refuses_stc_dao_queue_and_execution_calls_only() {
        let main = ChainId::new(1);
        let caller = AccountAddress::from_str("0x2").unwrap();
        let stc = stc_type_tag();
        let other_token = TypeTag::Struct(Box::new(StructTag {
            address: caller,
            module: Identifier::new("Other").unwrap(),
            name: Identifier::new("Other").unwrap(),
            type_params: vec![],
        }));

        let refused_calls = [
            entry_call(
                AccountAddress::ONE,
                "Dao",
                "queue_proposal_action",
                vec![stc.clone()],
            ),
            entry_call(AccountAddress::ONE, "Dao", "queue_proposal_action", vec![]),
            entry_call(
                AccountAddress::ONE,
                "TreasuryScripts",
                "execute_withdraw_proposal",
                vec![stc.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "TreasuryScripts",
                "execute_withdraw_proposal",
                vec![],
            ),
            entry_call(
                AccountAddress::ONE,
                "OnChainConfigScripts",
                "execute_on_chain_config_proposal",
                vec![other_token.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "OnChainConfigScripts",
                "execute_on_chain_config_proposal_v2",
                vec![other_token.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModifyDaoConfigProposal",
                "execute",
                vec![stc.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "submit_module_upgrade_plan",
                vec![stc.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "execute_module_upgrade_plan_propose",
                vec![stc],
            ),
        ];
        for call in &refused_calls {
            assert_eq!(
                check_payload(main, caller, call),
                Err(RefusedPayload::DaoAction)
            );
            assert_eq!(check_payload(ChainId::new(255), caller, call), Ok(()));
        }

        let allowed_calls = [
            entry_call(
                AccountAddress::ONE,
                "Dao",
                "queue_proposal_action",
                vec![other_token.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModifyDaoConfigProposal",
                "execute",
                vec![other_token.clone()],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "submit_module_upgrade_plan",
                vec![other_token],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "update_module_upgrade_strategy",
                vec![],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "submit_upgrade_plan",
                vec![],
            ),
            entry_call(
                AccountAddress::ONE,
                "ModuleUpgradeScripts",
                "cancel_upgrade_plan",
                vec![],
            ),
            entry_call(
                AccountAddress::ONE,
                "TreasuryScripts",
                "withdraw_token_with_linear_withdraw_capability",
                vec![stc_type_tag()],
            ),
        ];
        for call in &allowed_calls {
            assert_eq!(check_payload(main, caller, call), Ok(()));
        }
    }

    #[test]
    fn other_networks_are_unaffected() {
        let script = TransactionPayload::Script(Script::new(vec![1, 2, 3], vec![], vec![]));
        let caller = AccountAddress::from_str("0x2").unwrap();
        for id in [251u8, 252, 253, 254, 255] {
            assert_eq!(check_payload(ChainId::new(id), caller, &script), Ok(()));
        }
    }

    #[test]
    fn listed_addresses_are_the_project_accounts() {
        assert_eq!(
            MAIN_PACKAGE_PUBLISHERS[0],
            AccountAddress::from_str("0x88d4db8660b9a4c5d91b8d0b40c578e2").unwrap()
        );
        assert_eq!(
            MAIN_PACKAGE_PUBLISHERS[1],
            AccountAddress::from_str("0x8c109349c6bd91411d6bc962e080c4a3").unwrap()
        );
    }
}
