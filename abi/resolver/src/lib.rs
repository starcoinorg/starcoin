// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use anyhow::Result;
use anyhow::{anyhow, ensure};
use move_model::script_into_module;
use starcoin_abi_types::{
    FieldABI, FunctionABI, FunctionParameterABI, ModuleABI, StructABI, StructInstantiation,
    TransactionScriptABI, TypeInstantiation, TypeParameterABI,
};
use starcoin_resource_viewer::module_cache::ModuleCache;
use starcoin_resource_viewer::resolver::Resolver;
use starcoin_vm_types::access::ModuleAccess;
use starcoin_vm_types::file_format::{
    CompiledModule, CompiledScript, FunctionDefinitionIndex, StructDefinitionIndex, Visibility,
};
use starcoin_vm_types::identifier::{IdentStr, Identifier};
use starcoin_vm_types::language_storage::{ModuleId, StructTag, TypeTag};
use starcoin_vm_types::normalized::{Function, Module, Struct, Type};
use starcoin_vm_types::state_view::StateView;

#[allow(clippy::upper_case_acronyms)]

/// Largest resolved type, in nodes, that the resolver builds. Type arguments are copied into
/// every field that uses them, so `Option<Option<...<u8>...>>` doubles per level; without a cap
/// one `contract.resolve_struct` call could allocate until the node ran out of memory.
pub const MAX_RESOLVED_TYPE_NODES: usize = 10_000;

fn within_node_budget(t: TypeInstantiation) -> Result<TypeInstantiation> {
    ensure!(
        t.node_count_up_to(MAX_RESOLVED_TYPE_NODES) <= MAX_RESOLVED_TYPE_NODES,
        "resolved type has more than {} nodes",
        MAX_RESOLVED_TYPE_NODES
    );
    Ok(t)
}

pub struct ABIResolver<'a> {
    resolver: Resolver<'a>,
}

impl<'a> ABIResolver<'a> {
    pub fn new(state: &'a dyn StateView) -> Self {
        Self {
            resolver: Resolver::new(state),
        }
    }

    pub fn new_with_module_cache(state: &'a dyn StateView, cache: ModuleCache) -> Self {
        Self {
            resolver: Resolver::new_with_cache(state, cache),
        }
    }

    pub fn resolve_module(&self, module_id: &ModuleId) -> Result<ModuleABI> {
        let module = self
            .resolver
            .get_module(module_id.address(), module_id.name())?;
        self.resolve_compiled_module(module.as_ref())
    }

    /// Resolve module by code, the code do not on chain.
    pub fn resolve_module_code(&self, code: &[u8]) -> Result<ModuleABI> {
        let module = CompiledModule::deserialize(code)?;
        // the code do not on chain, so put it to module cache.
        self.resolver.update_cache(module.clone());
        self.resolve_compiled_module(&module)
    }

    fn resolve_compiled_module(&self, module: &CompiledModule) -> Result<ModuleABI> {
        let m = Module::new(module);
        let module_id = m.module_id();
        let structs = m
            .structs
            .iter()
            .map(|(name, s)| self.struct_to_abi(&module_id, name, s))
            .collect::<Result<Vec<_>>>()?;
        let functions = m
            .exposed_functions
            .iter()
            // .filter(|(_, func)| func.visibility == Visibility::Script) // only script functions
            .filter(|(_, func)| func.visibility as u8 == Visibility::DEPRECATED_SCRIPT) // only script functions
            .map(|(name, func)| self.function_to_abi(&module_id, name.as_ident_str(), func))
            .collect::<Result<Vec<_>>>()?;
        Ok(ModuleABI::new(m.module_id(), structs, functions))
    }

    pub fn resolve_script(&self, script_code: Vec<u8>) -> Result<TransactionScriptABI> {
        let script = CompiledScript::deserialize(&script_code)?;
        let script_mod = script_into_module(script);

        let m = Module::new(&script_mod);
        anyhow::ensure!(
            m.exposed_functions.len() == 1,
            "script should only contain one function"
        );
        let mut functions = m
            .exposed_functions
            .iter()
            .map(|(name, func)| self.function_to_abi(&m.module_id(), name.as_ident_str(), func))
            .collect::<Result<Vec<_>>>()?;
        let entrypoint = functions.pop().unwrap();
        Ok(TransactionScriptABI::new(
            entrypoint.name().to_string(),
            entrypoint.doc().to_string(),
            script_code,
            entrypoint.ty_args().to_vec(),
            entrypoint.args().to_vec(),
        ))
    }

    pub fn resolve_struct_tag(&self, struct_tag: &StructTag) -> Result<StructInstantiation> {
        self.resolve_struct_tag_with_depth(struct_tag, 0)
    }

    fn resolve_struct_tag_with_depth(
        &self,
        struct_tag: &StructTag,
        depth: usize,
    ) -> Result<StructInstantiation> {
        ensure!(
            depth <= starcoin_vm_types::parser::MAX_TYPE_TAG_NESTING,
            "type tag nesting exceeds limit {}",
            starcoin_vm_types::parser::MAX_TYPE_TAG_NESTING
        );
        let struct_abi =
            self.resolve_struct(&struct_tag.module_id(), struct_tag.name.as_ident_str())?;
        let ty_args = struct_tag
            .type_params
            .iter()
            .map(|ty| self.resolve_type_tag_with_depth(ty, depth + 1))
            .collect::<Result<Vec<_>>>()?;
        let mut budget = MAX_RESOLVED_TYPE_NODES;
        let inst = struct_abi.instantiations_with_budget(&ty_args, &mut budget)?;
        ensure!(
            inst.node_count_up_to(MAX_RESOLVED_TYPE_NODES) <= MAX_RESOLVED_TYPE_NODES,
            "resolved type has more than {} nodes",
            MAX_RESOLVED_TYPE_NODES
        );
        Ok(inst)
    }

    pub fn resolve_type_tag(&self, type_tag: &TypeTag) -> Result<TypeInstantiation> {
        self.resolve_type_tag_with_depth(type_tag, 0)
    }

    fn resolve_type_tag_with_depth(
        &self,
        type_tag: &TypeTag,
        depth: usize,
    ) -> Result<TypeInstantiation> {
        ensure!(
            depth <= starcoin_vm_types::parser::MAX_TYPE_TAG_NESTING,
            "type tag nesting exceeds limit {}",
            starcoin_vm_types::parser::MAX_TYPE_TAG_NESTING
        );
        Ok(match type_tag {
            TypeTag::Bool => TypeInstantiation::Bool,
            TypeTag::U8 => TypeInstantiation::U8,
            TypeTag::U64 => TypeInstantiation::U64,
            TypeTag::U128 => TypeInstantiation::U128,
            TypeTag::Address => TypeInstantiation::Address,

            TypeTag::Signer => TypeInstantiation::Signer,
            TypeTag::Vector(sub_type) => TypeInstantiation::new_vector(
                self.resolve_type_tag_with_depth(sub_type, depth + 1)?,
            ),
            TypeTag::Struct(struct_type) => within_node_budget(
                TypeInstantiation::new_struct_instantiation(
                    self.resolve_struct_tag_with_depth(struct_type, depth)?,
                ),
            )?,

            TypeTag::U16 => TypeInstantiation::U16,
            TypeTag::U32 => TypeInstantiation::U32,
            TypeTag::U256 => TypeInstantiation::U256,
        })
    }

    pub fn resolve_struct(&self, module_id: &ModuleId, name: &IdentStr) -> Result<StructABI> {
        let module = self
            .resolver
            .get_module(module_id.address(), module_id.name())?;
        let struct_def = find_struct_def_in_module(module.as_ref(), name)?;
        let (name, s) = Struct::new(&module, module.struct_def_at(struct_def));
        self.struct_to_abi(module_id, &name, &s)
    }
    pub fn resolve_type(&self, ty: &Type) -> Result<TypeInstantiation> {
        Ok(match ty {
            Type::Bool => TypeInstantiation::Bool,
            Type::U8 => TypeInstantiation::U8,
            Type::U64 => TypeInstantiation::U64,
            Type::U128 => TypeInstantiation::U128,
            Type::Address => TypeInstantiation::Address,
            Type::Signer => TypeInstantiation::Signer,
            Type::Struct {
                address,
                module,
                name,
                type_arguments,
            } => {
                let struct_abi = self.resolve_struct(
                    &ModuleId::new(*address, module.clone()),
                    name.as_ident_str(),
                )?;
                let type_args = type_arguments
                    .iter()
                    .map(|t| self.resolve_type(t))
                    .collect::<Result<Vec<_>>>()?;
                let mut budget = MAX_RESOLVED_TYPE_NODES;
                let inst_struct_abi = struct_abi.instantiations_with_budget(&type_args, &mut budget)?;
                within_node_budget(TypeInstantiation::new_struct_instantiation(inst_struct_abi))?
            }
            Type::Vector(sub_ty) => TypeInstantiation::new_vector(self.resolve_type(sub_ty)?),
            Type::TypeParameter(i) => TypeInstantiation::TypeParameter(*i as usize),
            Type::Reference(ty) => {
                TypeInstantiation::Reference(false, Box::new(self.resolve_type(ty)?))
            }
            Type::MutableReference(ty) => {
                TypeInstantiation::Reference(true, Box::new(self.resolve_type(ty)?))
            }

            Type::U16 => TypeInstantiation::U16,
            Type::U32 => TypeInstantiation::U32,
            Type::U256 => TypeInstantiation::U256,
        })
    }

    pub fn resolve_module_function_index(
        &self,
        module_id: &ModuleId,
        function_idx: u16,
    ) -> Result<FunctionABI> {
        let module = self
            .resolver
            .get_module(module_id.address(), module_id.name())?;
        if function_idx as usize >= module.function_defs.len() {
            return Err(anyhow!(
                "Function index {} out of range in {:?}",
                function_idx,
                module.self_id(),
            ));
        }
        let function_def = module.function_def_at(FunctionDefinitionIndex::new(function_idx));
        let (func_name, func) = Function::new(&module, function_def);
        self.function_to_abi(module_id, &func_name, &func)
    }

    pub fn resolve_function(
        &self,
        module_id: &ModuleId,
        function_name: &IdentStr,
    ) -> Result<FunctionABI> {
        let module = self
            .resolver
            .get_module(module_id.address(), module_id.name())?;
        let function_def_idx = find_function_def_in_module(module.as_ref(), function_name)?;
        let function_def = module.function_def_at(function_def_idx);
        let (_func_name, func) = Function::new(module.as_ref(), function_def);
        self.function_to_abi(module_id, function_name, &func)
    }

    /// resolve function with concrete type args.
    pub fn resolve_function_instantiation(
        &self,
        module_id: &ModuleId,
        function_name: &IdentStr,
        type_args: &[TypeTag],
    ) -> Result<FunctionABI> {
        let script_function_abi = self.resolve_function(module_id, function_name)?;
        let type_args = type_args
            .iter()
            .map(|t| self.resolve_type_tag(t))
            .collect::<Result<Vec<_>>>()?;
        Ok(FunctionABI::new(
            script_function_abi.name().to_string(),
            script_function_abi.module_name().clone(),
            script_function_abi.doc().to_string(),
            script_function_abi.ty_args().to_vec(),
            script_function_abi
                .args()
                .iter()
                .map(|arg| {
                    let mut budget = MAX_RESOLVED_TYPE_NODES;
                    Ok(FunctionParameterABI::new(
                        arg.name().to_string(),
                        within_node_budget(arg.type_abi().subst_with_budget(
                            &type_args,
                            &mut budget,
                            0,
                        )?)?,
                        arg.doc().to_string(),
                    ))
                })
                .collect::<Result<Vec<_>>>()?,
            script_function_abi
                .returns()
                .iter()
                .map(|r| {
                    let mut budget = MAX_RESOLVED_TYPE_NODES;
                    within_node_budget(r.subst_with_budget(&type_args, &mut budget, 0)?)
                })
                .collect::<Result<Vec<_>>>()?,
        ))
    }

    fn struct_to_abi(
        &self,
        module_id: &ModuleId,
        name: &Identifier,
        s: &Struct,
    ) -> Result<StructABI> {
        let fields: Result<Vec<_>> = s
            .fields
            .iter()
            .map(|f| {
                Ok(FieldABI::new(
                    f.name.to_string(),
                    String::new(),
                    self.resolve_type(&f.type_)?,
                ))
            })
            .collect();
        let type_parameters = s
            .type_parameters
            .iter()
            .enumerate()
            .map(|(i, ab)| TypeParameterABI::new(format!("T{}", i), ab.constraints, ab.is_phantom))
            .collect();
        let abi = StructABI::new(
            name.to_string(),
            module_id.clone(),
            String::new(),
            type_parameters,
            fields?,
            s.abilities,
        );
        Ok(abi)
    }

    fn function_to_abi(
        &self,
        module_id: &ModuleId,
        name: &IdentStr,
        func: &Function,
    ) -> Result<FunctionABI> {
        let type_parameters = func
            .type_parameters
            .iter()
            .enumerate()
            .map(|(i, ab)| TypeParameterABI::new(format!("T{}", i), *ab, false))
            .collect();
        let parameters = func
            .parameters
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let ty = self.resolve_type(t)?;
                Ok(FunctionParameterABI::new(
                    format!("p{}", i),
                    ty,
                    String::new(),
                ))
            })
            .collect::<Result<Vec<_>>>()?;
        let ret_types = func
            .return_
            .iter()
            .map(|t| {
                let ty = self.resolve_type(t)?;
                Ok(ty)
            })
            .collect::<Result<Vec<_>>>()?;
        Ok(FunctionABI::new(
            name.to_string(),
            module_id.clone(),
            String::new(),
            type_parameters,
            parameters,
            ret_types,
        ))
    }
}

fn find_function_def_in_module(
    module: &CompiledModule,
    name: &IdentStr,
) -> Result<FunctionDefinitionIndex> {
    for (i, defs) in module.function_defs().iter().enumerate() {
        let func_handle = module.function_handle_at(defs.function);
        if module.identifier_at(func_handle.name) == name {
            return Ok(FunctionDefinitionIndex::new(i as u16));
        }
    }
    Err(anyhow!(
        "Function {:?} not found in {:?}",
        name,
        module.self_id()
    ))
}
fn find_struct_def_in_module(
    module: &CompiledModule,
    name: &IdentStr,
) -> Result<StructDefinitionIndex> {
    for (i, defs) in module.struct_defs().iter().enumerate() {
        let st_handle = module.struct_handle_at(defs.struct_handle);
        if module.identifier_at(st_handle.name) == name {
            return Ok(StructDefinitionIndex::new(i as u16));
        }
    }
    Err(anyhow!(
        "Struct {:?} not found in {:?}",
        name,
        module.self_id()
    ))
}

#[cfg(test)]
mod tests {
    use crate::ABIResolver;
    use anyhow::Result;
    use starcoin_vm_types::access_path::DataPath;
    use starcoin_vm_types::account_address::AccountAddress;
    use starcoin_vm_types::account_config::genesis_address;
    use starcoin_vm_types::file_format::CompiledModule;
    use starcoin_vm_types::identifier::Identifier;
    use starcoin_vm_types::language_storage::ModuleId;
    use starcoin_vm_types::normalized::Module;
    use starcoin_vm_types::parser::parse_struct_tag;
    use starcoin_vm_types::state_store::state_key::StateKey;
    use starcoin_vm_types::state_view::StateView;
    use std::collections::BTreeMap;

    pub struct InMemoryStateView {
        modules: BTreeMap<ModuleId, CompiledModule>,
    }
    impl InMemoryStateView {
        pub fn new(modules: Vec<CompiledModule>) -> Self {
            Self {
                modules: modules.into_iter().map(|m| (m.self_id(), m)).collect(),
            }
        }
    }
    impl StateView for InMemoryStateView {
        fn get_state_value(&self, state_key: &StateKey) -> Result<Option<Vec<u8>>> {
            match state_key {
                StateKey::AccessPath(access_path) => {
                    let module_id = match &access_path.path {
                        DataPath::Code(name) => ModuleId::new(access_path.address, name.clone()),
                        _ => anyhow::bail!("no data"),
                    };
                    Ok(self.modules.get(&module_id).map(|m| {
                        let mut data = vec![];
                        m.serialize(&mut data).unwrap();
                        data
                    }))
                }
                StateKey::TableItem(_table_item) => {
                    anyhow::bail!("no need table_item")
                }
            }
        }

        fn is_genesis(&self) -> bool {
            todo!()
        }
    }

    #[test]
    fn test_resolver_abi() {
        let modules = stdlib::load_latest_stable_compiled_modules().unwrap().1;
        let view = InMemoryStateView::new(modules);
        let r = ABIResolver::new(&view);
        // test module ok
        {
            let m = ModuleId::new(genesis_address(), Identifier::new("Dao").unwrap());
            r.resolve_module(&m).unwrap();
        }
        // test struct tag
        {
            let st = parse_struct_tag(
                "0x1::Dao::Proposal<0x1::STC::STC, 0x1::MintDaoProposal::MintToken>",
            )
            .unwrap();
            r.resolve_struct_tag(&st).unwrap();
        }
        // test struct def
        {
            let m = ModuleId::new(genesis_address(), Identifier::new("Dao").unwrap());
            let s = Identifier::new("Proposal").unwrap();
            let func_abi = r.resolve_struct(&m, s.as_ident_str()).unwrap();
            println!("{}", serde_json::to_string_pretty(&func_abi).unwrap());
        }

        // test resolve module function index
        {
            let m = ModuleId::new(genesis_address(), Identifier::new("Dao").unwrap());
            let f = r.resolve_module_function_index(&m, 0).unwrap();
            assert_eq!(f.name(), "cast_vote");
        }

        // test resolve module function index overflow
        {
            let m = ModuleId::new(genesis_address(), Identifier::new("Dao").unwrap());
            assert!(r.resolve_module_function_index(&m, 31).is_err())
        }
    }

    #[test]
    fn nested_generic_struct_stops_at_the_node_budget() {
        let modules = stdlib::load_latest_stable_compiled_modules().unwrap().1;
        let view = InMemoryStateView::new(modules);
        let r = ABIResolver::new(&view);
        // Option<T> holds T twice (type argument and `vec: vector<T>`), so each level doubles.
        let nested = |levels: usize| {
            format!(
                "{}u8{}",
                "0x1::Option::Option<".repeat(levels),
                ">".repeat(levels)
            )
        };
        r.resolve_struct_tag(&parse_struct_tag(&nested(8)).unwrap())
            .unwrap();
        let err = r
            .resolve_struct_tag(&parse_struct_tag(&nested(40)).unwrap())
            .unwrap_err();
        assert!(err.to_string().contains("more than"), "{}", err);
    }

    #[test]
    fn test_normalized() {
        let modules = stdlib::load_latest_stable_compiled_modules().unwrap().1;
        let dao = modules
            .iter()
            .find(|m| {
                m.self_id() == ModuleId::new(genesis_address(), Identifier::new("Dao").unwrap())
            })
            .unwrap();
        let _m = Module::new(dao);
    }

    #[test]
    fn test_resolve_self_dep_module_code() {
        let test_source = r#"
        module {{sender}}::TestModule {
            struct A has copy, store{
            }
            struct B has key{
                a: vector<A>,
            }
        }
        "#;
        let address = AccountAddress::random();
        let module: starcoin_vm_types::transaction::Module =
            test_helper::executor::compile_modules_with_address(address, test_source)
                .pop()
                .unwrap();
        let modules = stdlib::load_latest_stable_compiled_modules().unwrap().1;
        let view = InMemoryStateView::new(modules);
        let r = ABIResolver::new(&view);
        let _abi = r.resolve_module_code(module.code()).unwrap();
    }
}
