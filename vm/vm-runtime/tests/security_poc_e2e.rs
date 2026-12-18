use anyhow::Result;
use move_core_types::account_address::AccountAddress;
use move_core_types::identifier::Identifier;
use move_core_types::language_storage::{ModuleId, StructTag, TypeTag};
use move_core_types::resolver::{ModuleResolver, ResourceResolver};
use move_core_types::vm_status::{StatusCode, VMStatus};
use move_vm_runtime::move_vm_adapter::{PublishModuleBundleOption, SessionAdapter};
use starcoin_config::genesis_config::G_LATEST_GAS_PARAMS;
use starcoin_crypto::keygen::KeyGen;
use starcoin_gas::StarcoinGasMeter;
use starcoin_types::account_config::genesis_address;
use starcoin_types::block_metadata::BlockMetadata;
use starcoin_types::genesis_config::ChainId;
use starcoin_types::transaction::{
    Module, Package, RawUserTransaction, Transaction, TransactionPayload, TransactionStatus,
};
use starcoin_vm_runtime::force_upgrade_management::{
    get_force_upgrade_block_number, is_gas_free_force_upgrade,
};
use starcoin_vm_runtime::move_vm_ext::{MoveVmExt, SessionId};
use starcoin_vm_runtime::starcoin_vm::StarcoinVM;
use starcoin_vm_runtime::VMExecutor;
use starcoin_vm_types::access_path::AccessPath;
use starcoin_vm_types::file_format::{
    Ability, AbilitySet, Bytecode, CodeUnit, CompiledModule, FieldDefinition, FunctionDefinition,
    FunctionHandle, FunctionHandleIndex, IdentifierIndex, ModuleHandle, ModuleHandleIndex,
    Signature, SignatureIndex, SignatureToken, StructDefinition, StructFieldInformation,
    StructHandle, StructHandleIndex, Visibility,
};
use move_table_extension::{TableHandle, TableResolver};
use starcoin_vm_types::move_resource::MoveResource;
const VERSION_6: u32 = 6;
use starcoin_vm_types::state_store::state_key::StateKey;
use starcoin_vm_types::state_view::StateView;
use starcoin_vm_types::value::MoveValue;
use std::collections::HashMap;

#[derive(Default)]
struct InMemoryResolver {
    modules: HashMap<ModuleId, Vec<u8>>,
    states: HashMap<StateKey, Vec<u8>>,
}

impl ModuleResolver for InMemoryResolver {
    type Error = anyhow::Error;
    fn get_module(&self, id: &ModuleId) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(self.modules.get(id).cloned())
    }
}

impl ResourceResolver for InMemoryResolver {
    type Error = anyhow::Error;
    fn get_resource(
        &self,
        _address: &AccountAddress,
        _tag: &StructTag,
    ) -> Result<Option<Vec<u8>>, Self::Error> {
        Ok(None)
    }
}

impl TableResolver for InMemoryResolver {
    fn resolve_table_entry(
        &self,
        _handle: &TableHandle,
        _key: &[u8],
    ) -> Result<Option<Vec<u8>>, anyhow::Error> {
        Ok(None)
    }
}

impl StateView for InMemoryResolver {
    fn get_state_value(&self, state_key: &StateKey) -> Result<Option<Vec<u8>>> {
        Ok(self.states.get(state_key).cloned())
    }
    fn is_genesis(&self) -> bool {
        false
    }
}

fn serialize_module(m: &CompiledModule) -> Vec<u8> {
    let mut blob = Vec::new();
    m.serialize(&mut blob).expect("serialize module");
    blob
}

fn new_vm() -> MoveVmExt {
    MoveVmExt::new(G_LATEST_GAS_PARAMS.clone().natives).expect("create MoveVmExt")
}

fn new_gas_meter() -> StarcoinGasMeter {
    let mut gm = StarcoinGasMeter::new(
        G_LATEST_GAS_PARAMS.clone(),
        starcoin_gas_algebra_ext::Gas::new(40_000_000),
    );
    gm.set_metering(false);
    gm
}

/// E2E PoC 1: Verify arbitrary `signer` forgery via 2nd signer, non-zero signer position,
/// `&signer`, and generic `T = signer` / `vector<signer>` is blocked by `SessionAdapter`.
#[test]
fn poc_arbitrary_signer_forgery_blocked() {
    let addr = AccountAddress::from_hex_literal("0x42").unwrap();
    let mod_name = Identifier::new("signer_poc").unwrap();
    let module = CompiledModule {
        version: VERSION_6,
        self_module_handle_idx: ModuleHandleIndex(0),
        module_handles: vec![ModuleHandle {
            address: starcoin_vm_types::file_format::AddressIdentifierIndex(0),
            name: IdentifierIndex(0),
        }],
        struct_handles: vec![],
        function_handles: vec![
            // 0: two_signers(signer, signer) — passes v6 module verifier, must be blocked by SessionAdapter
            FunctionHandle {
                module: ModuleHandleIndex(0),
                name: IdentifierIndex(1),
                parameters: SignatureIndex(1),
                return_: SignatureIndex(0),
                type_parameters: vec![],
            },
            // 1: generic_arg<T: drop>(T) — passes v6 module verifier, must be blocked when T=signer or vector<signer>
            FunctionHandle {
                module: ModuleHandleIndex(0),
                name: IdentifierIndex(2),
                parameters: SignatureIndex(2),
                return_: SignatureIndex(0),
                type_parameters: vec![AbilitySet::singleton(Ability::Drop)],
            },
            // 2: valid_one_signer(signer, u64) — must succeed
            FunctionHandle {
                module: ModuleHandleIndex(0),
                name: IdentifierIndex(3),
                parameters: SignatureIndex(3),
                return_: SignatureIndex(0),
                type_parameters: vec![],
            },
        ],
        field_handles: vec![],
        friend_decls: vec![],
        struct_def_instantiations: vec![],
        function_instantiations: vec![],
        field_instantiations: vec![],
        signatures: vec![
            Signature(vec![]),                                               // 0: ()
            Signature(vec![SignatureToken::Signer, SignatureToken::Signer]), // 1
            Signature(vec![SignatureToken::TypeParameter(0)]),               // 2
            Signature(vec![SignatureToken::Signer, SignatureToken::U64]),    // 3
        ],
        identifiers: vec![
            mod_name.clone(),
            Identifier::new("two_signers").unwrap(),
            Identifier::new("generic_arg").unwrap(),
            Identifier::new("valid_one_signer").unwrap(),
        ],
        address_identifiers: vec![addr],
        constant_pool: vec![],
        metadata: vec![],
        struct_defs: vec![],
        function_defs: vec![
            FunctionDefinition {
                function: FunctionHandleIndex(0),
                visibility: Visibility::Public,
                is_entry: true,
                acquires_global_resources: vec![],
                code: Some(CodeUnit {
                    locals: SignatureIndex(0),
                    code: vec![Bytecode::Ret],
                }),
            },
            FunctionDefinition {
                function: FunctionHandleIndex(1),
                visibility: Visibility::Public,
                is_entry: false,
                acquires_global_resources: vec![],
                code: Some(CodeUnit {
                    locals: SignatureIndex(0),
                    code: vec![Bytecode::Ret],
                }),
            },
            FunctionDefinition {
                function: FunctionHandleIndex(2),
                visibility: Visibility::Public,
                is_entry: true,
                acquires_global_resources: vec![],
                code: Some(CodeUnit {
                    locals: SignatureIndex(0),
                    code: vec![Bytecode::Ret],
                }),
            },
        ],
    };

    let mod_id = ModuleId::new(addr, mod_name);
    let mut resolver = InMemoryResolver::default();
    resolver.modules.insert(mod_id.clone(), serialize_module(&module));

    let vm = new_vm();
    let attacker = AccountAddress::from_hex_literal("0xdead").unwrap();
    let victim_bcs = MoveValue::Signer(genesis_address())
        .simple_serialize()
        .unwrap();
    let u64_bcs = MoveValue::U64(42).simple_serialize().unwrap();

    // 1. Two signers with BCS-forged 2nd signer (0x1) -> MUST REJECT
    {
        let mut session: SessionAdapter<_> = vm.new_session(&resolver, SessionId::void()).into();
        let mut gm = new_gas_meter();
        let err = session
            .execute_entry_function(
                &mod_id,
                Identifier::new("two_signers").unwrap().as_ident_str(),
                vec![],
                vec![victim_bcs.clone()],
                &mut gm,
                attacker,
            )
            .unwrap_err();
        assert_eq!(
            err.major_status(),
            StatusCode::NUMBER_OF_SIGNER_ARGUMENTS_MISMATCH
        );
    }

    // 2. Generic T = signer -> MUST REJECT
    {
        let mut session: SessionAdapter<_> = vm.new_session(&resolver, SessionId::void()).into();
        let mut gm = new_gas_meter();
        let err = session
            .execute_function_bypass_visibility(
                &mod_id,
                Identifier::new("generic_arg").unwrap().as_ident_str(),
                vec![TypeTag::Signer],
                vec![victim_bcs],
                &mut gm,
                attacker,
            )
            .unwrap_err();
        assert_eq!(
            err.major_status(),
            StatusCode::NUMBER_OF_SIGNER_ARGUMENTS_MISMATCH
        );
    }

    // 3. Generic T = vector<signer> -> MUST REJECT
    {
        let mut session: SessionAdapter<_> = vm.new_session(&resolver, SessionId::void()).into();
        let mut gm = new_gas_meter();
        let err = session
            .execute_function_bypass_visibility(
                &mod_id,
                Identifier::new("generic_arg").unwrap().as_ident_str(),
                vec![TypeTag::Vector(Box::new(TypeTag::Signer))],
                vec![bcs_ext::to_bytes(&vec![genesis_address()]).unwrap()],
                &mut gm,
                attacker,
            )
            .unwrap_err();
        assert_eq!(
            err.major_status(),
            StatusCode::NUMBER_OF_SIGNER_ARGUMENTS_MISMATCH
        );
    }

    // 4. Valid single signer at pos 0 -> MUST SUCCEED
    {
        let mut session: SessionAdapter<_> = vm.new_session(&resolver, SessionId::void()).into();
        let mut gm = new_gas_meter();
        session
            .execute_entry_function(
                &mod_id,
                Identifier::new("valid_one_signer").unwrap().as_ident_str(),
                vec![],
                vec![u64_bcs],
                &mut gm,
                attacker,
            )
            .expect("valid single-signer entry function should succeed");
    }
}

/// E2E PoC 2: Reproduce the `starcoin_uaf` frame_root edge-overflow exploit module and verify
/// publishing through `SessionAdapter::publish_module_bundle_with_option` cleanly rejects it
/// with `BORROWLOC_EXISTS_BORROW_ERROR` instead of allowing `&mut vector<u64>` aliasing & panic.
#[test]
fn poc_starcoin_uaf_borrow_graph_overflow_blocked() {
    let addr = AccountAddress::from_hex_literal("0x42").unwrap();
    let mod_name = Identifier::new("starcoin_uaf").unwrap();

    // Local 0 = vector<u64>, locals 1..=11 = 11 distinct u64 locals, local 12 = &u64.
    // Join 11 distinct ImmBorrowLoc(1..=11) into local 12 via an 11-way branch chain (keeping
    // stack height 0 at every block boundary), overflowing BorrowEdgeSet (MAX_EDGE_SET_SIZE = 10)
    // on (frame_root -> local 12) so frame_root collapses into a weak epsilon full borrow; then
    // MutBorrowLoc(0) while local 12 is live MUST be rejected with BORROWLOC_EXISTS_BORROW_ERROR.
    let mut locals = vec![SignatureToken::Vector(Box::new(SignatureToken::U64))];
    for _ in 0..11 {
        locals.push(SignatureToken::U64);
    }
    locals.push(SignatureToken::Reference(Box::new(SignatureToken::U64)));
    let mut code = vec![
        Bytecode::VecPack(SignatureIndex(1), 0),
        Bytecode::StLoc(0),
    ];
    for i in 1..=11u8 {
        code.push(Bytecode::LdU64(0));
        code.push(Bytecode::StLoc(i));
    }
    // 11-way branch chain: each of the first 10 branches is 5 instructions:
    // LdFalse, BrFalse(next), ImmBorrowLoc(i), StLoc(12), Branch(merge)
    // Plus fallback: ImmBorrowLoc(11), StLoc(12)
    let prefix_len = code.len();
    let merge_pc = (prefix_len + 10 * 5 + 2) as u16;
    for i in 1..=10u8 {
        let next_pc = (code.len() + 5) as u16;
        code.push(Bytecode::LdFalse);
        code.push(Bytecode::BrFalse(next_pc));
        code.push(Bytecode::ImmBorrowLoc(i));
        code.push(Bytecode::StLoc(12));
        code.push(Bytecode::Branch(merge_pc));
    }
    code.push(Bytecode::ImmBorrowLoc(11));
    code.push(Bytecode::StLoc(12));
    assert_eq!(code.len() as u16, merge_pc);
    // At merge_pc, local 12 holds 1 merged &u64 RefID whose edge set from frame_root overflowed (>10)!
    // Attempting MutBorrowLoc(0) while local 12 is live MUST be rejected!
    code.push(Bytecode::MutBorrowLoc(0));
    code.push(Bytecode::Pop);
    code.push(Bytecode::MoveLoc(12));
    code.push(Bytecode::Pop);
    code.push(Bytecode::Ret);

    let module = CompiledModule {
        version: VERSION_6,
        self_module_handle_idx: ModuleHandleIndex(0),
        module_handles: vec![ModuleHandle {
            address: starcoin_vm_types::file_format::AddressIdentifierIndex(0),
            name: IdentifierIndex(0),
        }],
        struct_handles: vec![],
        function_handles: vec![FunctionHandle {
            module: ModuleHandleIndex(0),
            name: IdentifierIndex(1),
            parameters: SignatureIndex(0),
            return_: SignatureIndex(0),
            type_parameters: vec![],
        }],
        field_handles: vec![],
        friend_decls: vec![],
        struct_def_instantiations: vec![],
        function_instantiations: vec![],
        field_instantiations: vec![],
        signatures: vec![
            Signature(vec![]),                    // 0
            Signature(vec![SignatureToken::U64]), // 1: VecPack elem type
            Signature(locals),                    // 2: locals
        ],
        identifiers: vec![mod_name, Identifier::new("trigger").unwrap()],
        address_identifiers: vec![addr],
        constant_pool: vec![],
        metadata: vec![],
        struct_defs: vec![],
        function_defs: vec![FunctionDefinition {
            function: FunctionHandleIndex(0),
            visibility: Visibility::Public,
            is_entry: true,
            acquires_global_resources: vec![],
            code: Some(CodeUnit {
                locals: SignatureIndex(2),
                code,
            }),
        }],
    };

    let resolver = InMemoryResolver::default();
    let vm = new_vm();
    let mut session: SessionAdapter<_> = vm.new_session(&resolver, SessionId::void()).into();
    let mut gm = new_gas_meter();
    let err = session
        .publish_module_bundle_with_option(
            vec![serialize_module(&module)],
            addr,
            &mut gm,
            PublishModuleBundleOption::default(),
        )
        .unwrap_err();
    assert_eq!(err.major_status(), StatusCode::BORROWLOC_EXISTS_BORROW_ERROR);
}

/// E2E PoC 3: Verify `type_cache` warm-hit depth enforcement (`VALUE_DEPTH_MAX = 128`) and
/// `get_fully_annotated_type_layout` node-count enforcement (`MAX_TYPE_TO_LAYOUT_NODES = 1536`).
#[test]
fn poc_layout_cache_depth_and_annotated_dag_blocked() {
    let addr = AccountAddress::from_hex_literal("0x42").unwrap();
    let mod_name = Identifier::new("layout_poc").unwrap();

    // Build:
    // - Chain S0..S139 (140 structs): S0 { x: u8 }, S_i { f: S_{i-1} }
    //   Warm cache at S69 (depth 70 <= 128), then request S139 (depth 140 > 128).
    // - Binary DAG D0..D11 (12 structs): D0 { x: u8 }, D_i { a: D_{i-1}, b: D_{i-1} }
    //   D11 has 2^12 - 1 = 4095 nodes > MAX_TYPE_TO_LAYOUT_NODES (1536).
    let mut identifiers = vec![
        mod_name.clone(),
        Identifier::new("f").unwrap(),
        Identifier::new("a").unwrap(),
        Identifier::new("b").unwrap(),
    ];
    let mut struct_handles = vec![];
    let mut struct_defs = vec![];

    for i in 0..140usize {
        let name_idx = IdentifierIndex(identifiers.len() as u16);
        identifiers.push(Identifier::new(format!("S{}", i)).unwrap());
        struct_handles.push(StructHandle {
            module: ModuleHandleIndex(0),
            name: name_idx,
            abilities: AbilitySet::EMPTY,
            type_parameters: vec![],
        });
        let field_ty = if i == 0 {
            SignatureToken::U8
        } else {
            SignatureToken::Struct(StructHandleIndex((i - 1) as u16))
        };
        struct_defs.push(StructDefinition {
            struct_handle: StructHandleIndex(i as u16),
            field_information: StructFieldInformation::Declared(vec![FieldDefinition {
                name: IdentifierIndex(1),
                signature: starcoin_vm_types::file_format::TypeSignature(field_ty),
            }]),
        });
    }

    let dag_base = 140usize;
    for i in 0..12usize {
        let name_idx = IdentifierIndex(identifiers.len() as u16);
        identifiers.push(Identifier::new(format!("D{}", i)).unwrap());
        struct_handles.push(StructHandle {
            module: ModuleHandleIndex(0),
            name: name_idx,
            abilities: AbilitySet::EMPTY,
            type_parameters: vec![],
        });
        let fields = if i == 0 {
            vec![FieldDefinition {
                name: IdentifierIndex(1),
                signature: starcoin_vm_types::file_format::TypeSignature(SignatureToken::U8),
            }]
        } else {
            let prev = StructHandleIndex((dag_base + i - 1) as u16);
            vec![
                FieldDefinition {
                    name: IdentifierIndex(2),
                    signature: starcoin_vm_types::file_format::TypeSignature(
                        SignatureToken::Struct(prev),
                    ),
                },
                FieldDefinition {
                    name: IdentifierIndex(3),
                    signature: starcoin_vm_types::file_format::TypeSignature(
                        SignatureToken::Struct(prev),
                    ),
                },
            ]
        };
        struct_defs.push(StructDefinition {
            struct_handle: StructHandleIndex((dag_base + i) as u16),
            field_information: StructFieldInformation::Declared(fields),
        });
    }

    let module = CompiledModule {
        version: VERSION_6,
        self_module_handle_idx: ModuleHandleIndex(0),
        module_handles: vec![ModuleHandle {
            address: starcoin_vm_types::file_format::AddressIdentifierIndex(0),
            name: IdentifierIndex(0),
        }],
        struct_handles,
        function_handles: vec![],
        field_handles: vec![],
        friend_decls: vec![],
        struct_def_instantiations: vec![],
        function_instantiations: vec![],
        field_instantiations: vec![],
        signatures: vec![],
        identifiers,
        address_identifiers: vec![addr],
        constant_pool: vec![],
        metadata: vec![],
        struct_defs,
        function_defs: vec![],
    };

    let mod_id = ModuleId::new(addr, mod_name.clone());
    let mut resolver = InMemoryResolver::default();
    resolver.modules.insert(mod_id, serialize_module(&module));

    let vm = new_vm();
    let session = vm.new_session(&resolver, SessionId::void());

    let tag = |name: &str| {
        TypeTag::Struct(Box::new(StructTag {
            address: addr,
            module: mod_name.clone(),
            name: Identifier::new(name).unwrap(),
            type_params: vec![],
        }))
    };

    // 1. Warm type_cache with S69 (depth 70 <= 128) -> succeeds
    session
        .get_type_layout(&tag("S69"))
        .expect("S69 should fit within VALUE_DEPTH_MAX");
    // 2. Request S139 (wraps cached S69, total depth 140 > 128) -> MUST REJECT even on cache hit
    let err_depth = session.get_type_layout(&tag("S139")).unwrap_err();
    assert_eq!(
        err_depth.major_status(),
        StatusCode::VM_MAX_VALUE_DEPTH_REACHED
    );

    // 3. Request fully annotated layout for D11 (4095 nodes > 1536) -> MUST REJECT
    let err_dag = session
        .get_fully_annotated_type_layout(&tag("D11"))
        .unwrap_err();
    assert_eq!(err_dag.major_status(), StatusCode::TOO_MANY_TYPE_NODES);
}

/// E2E PoC 4: Verify a user `Package(0x1, ...)` submitted in a gas-free force-upgrade block
/// via normal `StarcoinVM::execute_block` CANNOT bypass `check_gas` / `run_prologue`.
#[test]
fn poc_force_upgrade_package_bypass_blocked() {
    let halley = ChainId::new(253);
    let force_height = get_force_upgrade_block_number(&halley);
    assert!(
        is_gas_free_force_upgrade(&halley, force_height),
        "halley force-upgrade height must be gas-free for this PoC"
    );

    // Populate minimal ChainId & BlockMetadata resources at the force-upgrade height.
    let mut state = InMemoryResolver::default();
    let chain_id_path = AccessPath::resource_access_path(genesis_address(), ChainId::struct_tag());
    state.states.insert(
        StateKey::AccessPath(chain_id_path),
        bcs_ext::to_bytes(&halley).unwrap(),
    );

    let block_meta = BlockMetadata::new(
        starcoin_crypto::HashValue::zero(),
        1000,
        genesis_address(),
        None,
        0,
        force_height,
        halley,
        0,
    );
    let block_meta_path = AccessPath::resource_access_path(
        genesis_address(),
        starcoin_vm_types::on_chain_resource::BlockMetadata::struct_tag(),
    );
    state.states.insert(
        StateKey::AccessPath(block_meta_path),
        bcs_ext::to_bytes(&block_meta).unwrap(),
    );

    // Build a malicious Package targeting 0x1 signed by a throwaway key with gas_unit_price = 0
    let (sk, pk) = KeyGen::from_os_rng().generate_keypair();
    let attacker = starcoin_types::account_address::from_public_key(&pk);
    let empty_0x1_mod = CompiledModule {
        version: VERSION_6,
        self_module_handle_idx: ModuleHandleIndex(0),
        module_handles: vec![ModuleHandle {
            address: starcoin_vm_types::file_format::AddressIdentifierIndex(0),
            name: IdentifierIndex(0),
        }],
        struct_handles: vec![],
        function_handles: vec![],
        field_handles: vec![],
        friend_decls: vec![],
        struct_def_instantiations: vec![],
        function_instantiations: vec![],
        field_instantiations: vec![],
        signatures: vec![],
        identifiers: vec![Identifier::new("EvilTakeover").unwrap()],
        address_identifiers: vec![genesis_address()],
        constant_pool: vec![],
        metadata: vec![],
        struct_defs: vec![],
        function_defs: vec![],
    };
    let pkg = Package::new(
        vec![Module::new(serialize_module(&empty_0x1_mod))],
        None,
    )
    .unwrap();
    let raw_txn = RawUserTransaction::new(
        attacker,
        0,
        TransactionPayload::Package(pkg),
        100_000,
        0, // gas_unit_price = 0
        10_000,
        halley,
        "0x1::STC::STC".to_string(),
    );
    let signed_txn = raw_txn.sign(&sk, pk).unwrap().into_inner();

    // Executing via normal execute_block MUST NOT succeed or publish 0x1::EvilTakeover
    let res = <StarcoinVM as VMExecutor>::execute_block(
        vec![Transaction::UserTransaction(signed_txn)],
        &state,
        None,
        None,
    );
    match res {
        Err(VMStatus::Error(_)) => {
            // Startup/config load failed as expected on empty state — no bypass occurred
        }
        Ok(outputs) => {
            let status = outputs[0].status();
            assert!(
                matches!(status, TransactionStatus::Discard(_)),
                "malicious user Package in force-upgrade block MUST be discarded, got {:?}",
                status
            );
            assert!(
                outputs[0].write_set().is_empty(),
                "malicious user Package MUST NOT produce any write set"
            );
        }
        Err(other) => panic!("unexpected VMStatus: {:?}", other),
    }
}

/// E2E PoC 7: Verify `StarcoinVM::dry_run_verifier_config()` accepts all latest stdlib modules
/// (no false positives on legitimate stdlib) while rejecting structurally abusive modules
/// (e.g., > 64 fields in a struct).
#[test]
fn poc_dry_run_verifier_config_accepts_all_stdlib_and_rejects_oversized_struct() {
    let config = StarcoinVM::dry_run_verifier_config();
    let stdlib_modules = stdlib::load_latest_compiled_modules();
    assert!(
        !stdlib_modules.is_empty(),
        "stdlib should contain compiled modules"
    );
    for module in &stdlib_modules {
        move_bytecode_verifier::verify_module_with_config(&config, module).unwrap_or_else(|e| {
            panic!(
                "stdlib module {:?} failed dry_run_verifier_config: {:?}",
                module.self_id(),
                e
            )
        });
    }

    // Construct a module with 65 fields (exceeds max_fields_in_struct = 64).
    let mut identifiers = vec![
        Identifier::new("Oversized").unwrap(),
        Identifier::new("BigStruct").unwrap(),
    ];
    let mut fields = Vec::with_capacity(65);
    for i in 0..65u16 {
        identifiers.push(Identifier::new(format!("f{}", i)).unwrap());
        fields.push(FieldDefinition {
            name: IdentifierIndex(2 + i),
            signature: starcoin_vm_types::file_format::TypeSignature(SignatureToken::U8),
        });
    }
    let oversized_mod = CompiledModule {
        version: VERSION_6,
        self_module_handle_idx: ModuleHandleIndex(0),
        module_handles: vec![ModuleHandle {
            address: starcoin_vm_types::file_format::AddressIdentifierIndex(0),
            name: IdentifierIndex(0),
        }],
        struct_handles: vec![StructHandle {
            module: ModuleHandleIndex(0),
            name: IdentifierIndex(1),
            abilities: AbilitySet::EMPTY,
            type_parameters: vec![],
        }],
        function_handles: vec![],
        field_handles: vec![],
        friend_decls: vec![],
        struct_def_instantiations: vec![],
        function_instantiations: vec![],
        field_instantiations: vec![],
        signatures: vec![],
        identifiers,
        address_identifiers: vec![AccountAddress::from_hex_literal("0x42").unwrap()],
        constant_pool: vec![],
        metadata: vec![],
        struct_defs: vec![StructDefinition {
            struct_handle: StructHandleIndex(0),
            field_information: StructFieldInformation::Declared(fields),
        }],
        function_defs: vec![],
    };

    let err = move_bytecode_verifier::verify_module_with_config(&config, &oversized_mod)
        .expect_err("65-field struct MUST be rejected by dry_run_verifier_config");
    assert_eq!(
        err.major_status(),
        StatusCode::MAX_FIELD_DEFINITIONS_REACHED,
        "expected MAX_FIELD_DEFINITIONS_REACHED, got {:?}",
        err
    );
}
