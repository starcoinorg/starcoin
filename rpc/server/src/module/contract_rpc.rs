// Copyright (c) The Starcoin Core Contributors
// SPDX-License-Identifier: Apache-2.0

use crate::module::helpers::TransactionRequestFiller;
use crate::module::map_err;
use anyhow::format_err;
use futures::future::TryFutureExt;
use futures::FutureExt;
use once_cell::sync::Lazy;
use starcoin_abi_decoder::DecodedMoveValue;
use starcoin_abi_resolver::ABIResolver;
use starcoin_abi_types::{FunctionABI, ModuleABI, StructInstantiation};
use starcoin_account_api::AccountAsyncService;
use starcoin_config::NodeConfig;
use starcoin_dev::playground::{call_contract, dry_run_explain, PlaygroudService};
use starcoin_executor::VMMetrics;
use starcoin_resource_viewer::MoveValueAnnotator;
use starcoin_rpc_api::contract_api::ContractApi;
use starcoin_rpc_api::types::{
    AnnotatedMoveStructView, AnnotatedMoveValueView, ContractCall, DryRunOutputView,
    DryRunTransactionRequest, FunctionIdView, ModuleIdView, StrView, StructTagView,
};
use starcoin_rpc_api::FutureResult;
use starcoin_state_api::ChainStateAsyncService;
use starcoin_statedb::ChainStateDB;
use starcoin_storage::Storage;
use starcoin_txpool_api::TxPoolSyncService;
use starcoin_types::account_address::AccountAddress;
use starcoin_types::language_storage::{ModuleId, StructTag};
use starcoin_types::transaction::{DryRunTransaction, RawUserTransaction};
use starcoin_vm_types::access_path::AccessPath;
use starcoin_vm_types::language_storage::TypeTag;
use starcoin_vm_types::parser::{type_args_too_deep, type_tag_nesting, MAX_TYPE_TAG_NESTING};
use starcoin_vm_types::state_view::StateView;
use starcoin_vm_types::transaction::authenticator::AccountPublicKey;
use std::str::FromStr;
use std::sync::Arc;
use std::time::Duration;

const RPC_VM_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_CONCURRENT_RPC_VM_TASKS: usize = 8;

static RPC_VM_SEMAPHORE: Lazy<Arc<tokio::sync::Semaphore>> =
    Lazy::new(|| Arc::new(tokio::sync::Semaphore::new(MAX_CONCURRENT_RPC_VM_TASKS)));

async fn run_blocking_with_timeout<F, T>(f: F) -> anyhow::Result<T>
where
    F: FnOnce() -> anyhow::Result<T> + Send + 'static,
    T: Send + 'static,
{
    let permit = RPC_VM_SEMAPHORE
        .clone()
        .try_acquire_owned()
        .map_err(|_| format_err!("RPC VM execution busy: too many concurrent requests"))?;
    tokio::time::timeout(
        RPC_VM_TIMEOUT,
        tokio::task::spawn_blocking(move || {
            let _permit = permit;
            f()
        }),
    )
    .await
    .map_err(|_| format_err!("RPC VM execution timed out after {:?}", RPC_VM_TIMEOUT))?
    .map_err(|e| format_err!("RPC VM execution task failed: {}", e))?
}

pub struct ContractRpcImpl<Account, Pool, State> {
    pub(crate) account: Option<Account>,
    pub(crate) pool: Pool,
    pub(crate) chain_state: State,
    pub(crate) node_config: Arc<NodeConfig>,
    playground: PlaygroudService,
    storage: Arc<Storage>,
}

impl<Account, Pool, State> ContractRpcImpl<Account, Pool, State>
where
    Account: AccountAsyncService + 'static,
    Pool: TxPoolSyncService + 'static,
    State: ChainStateAsyncService + 'static,
{
    pub fn new(
        node_config: Arc<NodeConfig>,
        account: Option<Account>,
        pool: Pool,
        chain_state: State,
        playground: PlaygroudService,
        storage: Arc<Storage>,
    ) -> Self {
        Self {
            account,
            pool,
            chain_state,
            node_config,
            playground,
            storage,
        }
    }
    fn txn_request_filler(&self) -> TransactionRequestFiller<Account, Pool, State> {
        TransactionRequestFiller {
            account: self.account.clone(),
            pool: self.pool.clone(),
            chain_state: self.chain_state.clone(),
            node_config: self.node_config.clone(),
        }
    }
}

impl<Account, Pool, State> ContractApi for ContractRpcImpl<Account, Pool, State>
where
    Account: AccountAsyncService + 'static,
    Pool: TxPoolSyncService + 'static,
    State: ChainStateAsyncService + 'static,
{
    fn get_code(&self, module_id: StrView<ModuleId>) -> FutureResult<Option<StrView<Vec<u8>>>> {
        let service = self.chain_state.clone();
        let f = async move {
            let code = service.get(AccessPath::from(&module_id.0)).await?;
            Ok(code.map(StrView))
        };
        Box::pin(f.map_err(map_err).boxed())
    }

    fn get_resource(
        &self,
        addr: AccountAddress,
        resource_type: StrView<StructTag>,
    ) -> FutureResult<Option<AnnotatedMoveStructView>> {
        let service = self.chain_state.clone();
        let playground = self.playground.clone();
        let f = async move {
            if type_tag_nesting(&TypeTag::Struct(Box::new(resource_type.0.clone())))
                > MAX_TYPE_TAG_NESTING
            {
                return Err(format_err!(
                    "type tag nesting exceeds limit {}",
                    MAX_TYPE_TAG_NESTING
                ));
            }
            let state_root = service.clone().state_root().await?;
            let data = service
                .get(AccessPath::resource_access_path(
                    addr,
                    resource_type.0.clone(),
                ))
                .await?;
            match data {
                None => Ok(None),
                Some(d) => {
                    let struct_tag = resource_type.0;
                    let value = run_blocking_with_timeout(move || {
                        playground.view_resource(state_root, &struct_tag, d.as_slice())
                    })
                    .await?;
                    Ok(Some(value.into()))
                }
            }
        };
        Box::pin(f.map_err(map_err).boxed())
    }
    fn call(&self, call: ContractCall) -> FutureResult<Vec<AnnotatedMoveValueView>> {
        let service = self.chain_state.clone();
        let playground = self.playground.clone();
        let ContractCall {
            function_id,
            type_args,
            args,
        } = call;
        let f = async move {
            let type_args: Vec<TypeTag> = type_args.into_iter().map(|v| v.0).collect();
            if type_args_too_deep(&type_args) {
                return Err(format_err!(
                    "type arguments nesting exceeds limit {}",
                    MAX_TYPE_TAG_NESTING
                ));
            }
            let state_root = service.state_root().await?;
            let args = args.into_iter().map(|v| v.0).collect();
            let output = run_blocking_with_timeout(move || {
                playground.call_contract(
                    state_root,
                    function_id.0.module,
                    function_id.0.function,
                    type_args,
                    args,
                )
            })
            .await?;
            Ok(output.into_iter().map(Into::into).collect())
        }
        .map_err(map_err);
        Box::pin(f.boxed())
    }

    fn call_v2(&self, call: ContractCall) -> FutureResult<Vec<DecodedMoveValue>> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let ContractCall {
            function_id,
            type_args,
            args,
        } = call;
        let metrics = self.playground.metrics.clone();
        let f = async move {
            let type_args: Vec<TypeTag> = type_args.into_iter().map(|v| v.0).collect();
            if type_args_too_deep(&type_args) {
                return Err(format_err!(
                    "type arguments nesting exceeds limit {}",
                    MAX_TYPE_TAG_NESTING
                ));
            }
            let state_root = service.state_root().await?;
            let args = args.into_iter().map(|v| v.0).collect();
            run_blocking_with_timeout(move || {
                let state = ChainStateDB::try_new(storage, Some(state_root))?;
                let output = call_contract(
                    &state,
                    function_id.0.module,
                    function_id.0.function.as_str(),
                    type_args,
                    args,
                    metrics,
                )?;
                let annotator = MoveValueAnnotator::new(&state);
                output
                    .into_iter()
                    .map(|(ty, v)| annotator.view_value(&ty, &v).map(Into::into))
                    .collect::<anyhow::Result<Vec<_>>>()
            })
            .await
        }
        .map_err(map_err);
        Box::pin(f.boxed())
    }

    fn dry_run(&self, txn: DryRunTransactionRequest) -> FutureResult<DryRunOutputView> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let txn_builder = self.txn_request_filler();
        let metrics = self.playground.metrics.clone();
        let f = async move {
            let state_root = service.state_root().await?;
            let DryRunTransactionRequest {
                transaction,
                sender_public_key,
            } = txn;

            let txn = txn_builder.fill_transaction(transaction).await?;
            run_blocking_with_timeout(move || {
                let state_view = ChainStateDB::try_new(storage, Some(state_root))?;
                dry_run(
                    &state_view,
                    DryRunTransaction {
                        raw_txn: txn,
                        public_key: sender_public_key.0,
                    },
                    metrics,
                )
            })
            .await
        }
        .map_err(map_err);
        Box::pin(f.boxed())
    }

    fn dry_run_raw(
        &self,
        raw_txn: String,
        sender_public_key: StrView<AccountPublicKey>,
    ) -> FutureResult<DryRunOutputView> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let metrics = self.playground.metrics.clone();
        let f = async move {
            let state_root = service.state_root().await?;
            let raw_txn = RawUserTransaction::from_str(raw_txn.as_str())?;
            if type_args_too_deep(raw_txn.payload().ty_args()) {
                return Err(format_err!(
                    "type arguments nesting exceeds limit {}",
                    MAX_TYPE_TAG_NESTING
                ));
            }
            run_blocking_with_timeout(move || {
                let state_view = ChainStateDB::try_new(storage, Some(state_root))?;
                dry_run(
                    &state_view,
                    DryRunTransaction {
                        raw_txn,
                        public_key: sender_public_key.0,
                    },
                    metrics,
                )
            })
            .await
        }
        .map_err(map_err);
        Box::pin(f.boxed())
    }

    fn resolve_function(&self, function_id: FunctionIdView) -> FutureResult<FunctionABI> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let fut = async move {
            let state_root = service.state_root().await?;
            run_blocking_with_timeout(move || {
                let state = ChainStateDB::try_new(storage, Some(state_root))?;
                ABIResolver::new(&state)
                    .resolve_function(&function_id.0.module, function_id.0.function.as_ident_str())
            })
            .await
        }
        .map_err(map_err);
        Box::pin(fut.boxed())
    }

    fn resolve_module_function_index(
        &self,
        module_id: ModuleIdView,
        function_idx: u16,
    ) -> FutureResult<FunctionABI> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let fut = async move {
            let state_root = service.state_root().await?;
            run_blocking_with_timeout(move || {
                let state = ChainStateDB::try_new(storage, Some(state_root))?;
                ABIResolver::new(&state).resolve_module_function_index(&module_id.0, function_idx)
            })
            .await
        }
        .map_err(map_err);
        Box::pin(fut.boxed())
    }

    fn resolve_struct(&self, struct_tag: StructTagView) -> FutureResult<StructInstantiation> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let fut = async move {
            if type_tag_nesting(&TypeTag::Struct(Box::new(struct_tag.0.clone())))
                > MAX_TYPE_TAG_NESTING
            {
                return Err(format_err!(
                    "type tag nesting exceeds limit {}",
                    MAX_TYPE_TAG_NESTING
                ));
            }
            let state_root = service.state_root().await?;
            run_blocking_with_timeout(move || {
                let state = ChainStateDB::try_new(storage, Some(state_root))?;
                ABIResolver::new(&state).resolve_struct_tag(&struct_tag.0)
            })
            .await
        }
        .map_err(map_err);
        Box::pin(fut.boxed())
    }

    fn resolve_module(&self, module_id: ModuleIdView) -> FutureResult<ModuleABI> {
        let service = self.chain_state.clone();
        let storage = self.storage.clone();
        let fut = async move {
            let state_root = service.state_root().await?;
            run_blocking_with_timeout(move || {
                let state = ChainStateDB::try_new(storage, Some(state_root))?;
                ABIResolver::new(&state).resolve_module(&module_id.0)
            })
            .await
        }
        .map_err(map_err);
        Box::pin(fut.boxed())
    }
}

pub fn dry_run<S: StateView>(
    state_view: &S,
    txn: DryRunTransaction,
    metrics: Option<VMMetrics>,
) -> anyhow::Result<DryRunOutputView> {
    dry_run_explain(state_view, txn, metrics)
}
