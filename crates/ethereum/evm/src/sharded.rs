use crate::{EthEvmConfig, RethReceiptBuilder};
use alloc::sync::Arc;
use alloy_consensus::{transaction::Recovered, transaction::Transaction as _, Header};
use alloy_evm::{
    block::{BlockExecutor, BlockExecutorFactory, BlockExecutorFor, CommitChanges},
    eth::{EthBlockExecutionCtx, EthBlockExecutorFactory, EthEvmFactory},
    Evm, EvmEnv, EvmFactory,
};
use alloy_primitives::{map::HashMap, Address, B256, TxKind, U256};
#[cfg(feature = "std")]
use alloy_rpc_types_engine::ExecutionData;
use core::{fmt::Debug, marker::PhantomData};
use rayon::prelude::*;
use reth_chainspec::ChainSpec;
use reth_ethereum_primitives::{EthPrimitives, TransactionSigned};
use reth_evm::{
    execute::{BatchBlockExecutor, BatchExecutorFactory},
    ConfigureEvm, EvmEnvFor, ExecutionCtxFor, NextBlockEnvAttributes,
};
use reth_evm::eth::EthEvmContext;
#[cfg(feature = "std")]
use reth_evm::{ConfigureEngineEvm, ExecutableTxIterator};
use reth_primitives_traits::{NodePrimitives, SealedBlock, SealedHeader};
use revm::{
    context::TxEnv,
    database::{states::bundle_state::BundleRetention, BundleState, CacheDB, State},
    state::{AccountInfo, Bytecode},
    Database as RevmDatabase, DatabaseRef, Inspector,
};

/// A configuration for a sharded EVM that uses 5 instances (1 global + 4 shards).
#[derive(Debug, Clone)]
pub struct ShardedEvmConfig {
    inner: EthEvmConfig,
    executor_factory: ShardedBlockExecutorFactory,
    special_contracts: Arc<Vec<Address>>,
}

impl ShardedEvmConfig {
    /// Creates a new sharded EVM configuration.
    pub fn new(chain_spec: Arc<ChainSpec>) -> Self {
        let inner = EthEvmConfig::new(chain_spec);
        let executor_factory = ShardedBlockExecutorFactory {
            inner: inner.executor_factory.clone(),
            special_contracts: Arc::new(Vec::new()),
        };
        Self { inner, executor_factory, special_contracts: Arc::new(Vec::new()) }
    }

    /// Sets the special contracts that should be executed in parallel shards.
    pub fn with_special_contracts(mut self, contracts: Vec<Address>) -> Self {
        let contracts = Arc::new(contracts);
        self.executor_factory.special_contracts = contracts.clone();
        self.special_contracts = contracts;
        self
    }
}

impl ConfigureEvm for ShardedEvmConfig {
    type Primitives = EthPrimitives;
    type Error = <EthEvmConfig as ConfigureEvm>::Error;
    type NextBlockEnvCtx = NextBlockEnvAttributes;
    type BlockExecutorFactory = ShardedBlockExecutorFactory;
    type BlockAssembler = <EthEvmConfig as ConfigureEvm>::BlockAssembler;

    fn block_executor_factory(&self) -> &Self::BlockExecutorFactory {
        &self.executor_factory
    }

    fn block_assembler(&self) -> &Self::BlockAssembler {
        self.inner.block_assembler()
    }

    fn evm_env(&self, header: &Header) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.evm_env(header)
    }

    fn next_evm_env(
        &self,
        parent: &Header,
        attributes: &Self::NextBlockEnvCtx,
    ) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.next_evm_env(parent, attributes)
    }

    fn context_for_block<'a>(
        &self,
        block: &'a SealedBlock<<Self::Primitives as NodePrimitives>::Block>,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        self.inner.context_for_block(block)
    }

    fn context_for_next_block(
        &self,
        parent: &SealedHeader<<Self::Primitives as NodePrimitives>::BlockHeader>,
        attributes: Self::NextBlockEnvCtx,
    ) -> Result<ExecutionCtxFor<'_, Self>, Self::Error> {
        self.inner.context_for_next_block(parent, attributes)
    }

    fn create_batch_executor<'a, DB, I>(
        &'a self,
        evm: <<Self::BlockExecutorFactory as BlockExecutorFactory>::EvmFactory as EvmFactory>::Evm<
            &'a mut State<DB>,
            I,
        >,
        ctx: <Self::BlockExecutorFactory as BlockExecutorFactory>::ExecutionCtx<'a>,
    ) -> impl BatchBlockExecutor<
        Receipt = <Self::Primitives as NodePrimitives>::Receipt,
        Transaction = <Self::BlockExecutorFactory as BlockExecutorFactory>::Transaction,
        Evm = <<Self::BlockExecutorFactory as BlockExecutorFactory>::EvmFactory as EvmFactory>::Evm<
            &'a mut State<DB>,
            I,
        >,
    >
    where
        DB: reth_evm::Database + 'a,
        I: Inspector<
                <<Self::BlockExecutorFactory as BlockExecutorFactory>::EvmFactory as EvmFactory>::Context<
                    &'a mut State<DB>,
                >,
            > + 'a,
    {
        self.executor_factory.create_batch_executor(evm, ctx)
    }
}

#[cfg(feature = "std")]
impl ConfigureEngineEvm<ExecutionData> for ShardedEvmConfig {
    fn evm_env_for_payload(&self, payload: &ExecutionData) -> Result<EvmEnvFor<Self>, Self::Error> {
        self.inner.evm_env_for_payload(payload)
    }

    fn context_for_payload<'a>(
        &self,
        payload: &'a ExecutionData,
    ) -> Result<ExecutionCtxFor<'a, Self>, Self::Error> {
        self.inner.context_for_payload(payload)
    }

    fn tx_iterator_for_payload(
        &self,
        payload: &ExecutionData,
    ) -> Result<impl ExecutableTxIterator<Self>, Self::Error> {
        self.inner.tx_iterator_for_payload(payload)
    }
}

/// Factory for creating sharded block executors.
#[derive(Debug, Clone)]
pub struct ShardedBlockExecutorFactory {
    inner: EthBlockExecutorFactory<RethReceiptBuilder, Arc<ChainSpec>, EthEvmFactory>,
    special_contracts: Arc<Vec<Address>>,
}

impl BlockExecutorFactory for ShardedBlockExecutorFactory {
    type Transaction = TransactionSigned;
    type Receipt = <EthPrimitives as NodePrimitives>::Receipt;
    type EvmFactory = EthEvmFactory;
    type ExecutionCtx<'a> = <EthBlockExecutorFactory<
        RethReceiptBuilder,
        Arc<ChainSpec>,
        EthEvmFactory,
    > as BlockExecutorFactory>::ExecutionCtx<'a>;

    fn evm_factory(&self) -> &Self::EvmFactory {
        self.inner.evm_factory()
    }

    fn create_executor<'a, DB, I>(
        &'a self,
        evm: <Self::EvmFactory as alloy_evm::EvmFactory>::Evm<&'a mut State<DB>, I>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> impl BlockExecutorFor<'a, Self, DB, I>
    where
        DB: reth_evm::Database + 'a,
        I: Inspector<
                <Self::EvmFactory as alloy_evm::EvmFactory>::Context<&'a mut State<DB>>,
            > + 'a,
    {
        let evm_env = EvmEnv { cfg_env: evm.ctx().cfg.clone(), block_env: evm.ctx().block.clone() };
        let inner_executor = alloy_evm::eth::EthBlockExecutor::new(
            evm,
            ctx.clone(),
            self.inner.spec(),
            self.inner.receipt_builder().clone(),
        );
        ShardedBlockExecutor {
            inner: inner_executor,
            factory: self.inner.clone(),
            ctx,
            special_contracts: self.special_contracts.clone(),
            evm_env,
            receipts: Vec::new(),
            gas_used: 0,
            blob_gas_used: 0,
        }
    }
}

impl BatchExecutorFactory for ShardedBlockExecutorFactory {
    type BatchExecutor<'a, DB, I> = ShardedBlockExecutor<'a, DB, I>
    where
        DB: reth_evm::Database + 'a,
        I: Inspector<
                <Self::EvmFactory as alloy_evm::EvmFactory>::Context<&'a mut State<DB>>,
            > + 'a;

    fn create_batch_executor<'a, DB, I>(
        &'a self,
        evm: <Self::EvmFactory as alloy_evm::EvmFactory>::Evm<&'a mut State<DB>, I>,
        ctx: Self::ExecutionCtx<'a>,
    ) -> Self::BatchExecutor<'a, DB, I>
    where
        DB: reth_evm::Database + 'a,
        I: Inspector<
                <Self::EvmFactory as alloy_evm::EvmFactory>::Context<&'a mut State<DB>>,
            > + 'a,
    {
        let evm_env = EvmEnv { cfg_env: evm.ctx().cfg.clone(), block_env: evm.ctx().block.clone() };
        let inner_executor = alloy_evm::eth::EthBlockExecutor::new(
            evm,
            ctx.clone(),
            self.inner.spec(),
            self.inner.receipt_builder().clone(),
        );
        ShardedBlockExecutor {
            inner: inner_executor,
            factory: self.inner.clone(),
            ctx,
            special_contracts: self.special_contracts.clone(),
            evm_env,
            receipts: Vec::new(),
            gas_used: 0,
            blob_gas_used: 0,
        }
    }
}

type EthInnerExecutor<'a, DB, I> = alloy_evm::eth::EthBlockExecutor<
    'a,
    <EthEvmFactory as EvmFactory>::Evm<&'a mut State<DB>, I>,
    &'a Arc<ChainSpec>,
    RethReceiptBuilder,
>;

pub struct ShardedBlockExecutor<'a, DB, I>
where
    DB: reth_evm::Database,
    I: Inspector<EthEvmContext<&'a mut State<DB>>>,
{
    inner: EthInnerExecutor<'a, DB, I>,
    factory: EthBlockExecutorFactory<RethReceiptBuilder, Arc<ChainSpec>, EthEvmFactory>,
    ctx: EthBlockExecutionCtx<'a>,
    special_contracts: Arc<Vec<Address>>,
    evm_env: EvmEnv,
    receipts: Vec<<EthPrimitives as NodePrimitives>::Receipt>,
    gas_used: u64,
    blob_gas_used: u64,
}

impl<DB, I> Debug for ShardedBlockExecutor<'_, DB, I>
where
    DB: reth_evm::Database,
    I: for<'a> Inspector<EthEvmContext<&'a mut State<DB>>>,
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ShardedBlockExecutor").finish_non_exhaustive()
    }
}

/// Wrapper to safely pass non-Sync types to rayon threads.
/// SAFETY: This assumes that the underlying type is actually Sync (e.g. Reth DBs)
/// or that we are careful not to access it in a way that violates safety.
struct UnsafeSyncWrapper<T>(T);
unsafe impl<T> Sync for UnsafeSyncWrapper<T> {}
unsafe impl<T> Send for UnsafeSyncWrapper<T> {}

struct SharedStateRef<'a, DB> {
    state: UnsafeSyncWrapper<*mut State<DB>>,
    gate: Arc<std::sync::Mutex<()>>,
    _marker: PhantomData<&'a mut State<DB>>,
}

impl<DB> Clone for SharedStateRef<'_, DB> {
    fn clone(&self) -> Self {
        Self {
            state: UnsafeSyncWrapper(self.state.0),
            gate: self.gate.clone(),
            _marker: PhantomData,
        }
    }
}

impl<DB> Debug for SharedStateRef<'_, DB> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedStateRef").finish_non_exhaustive()
    }
}

unsafe impl<DB> Send for SharedStateRef<'_, DB> {}
unsafe impl<DB> Sync for SharedStateRef<'_, DB> {}

impl<'a, DB> SharedStateRef<'a, DB> {
    fn new(state: &'a mut State<DB>) -> Self {
        Self {
            state: UnsafeSyncWrapper(state as *mut State<DB>),
            gate: Arc::new(std::sync::Mutex::new(())),
            _marker: PhantomData,
        }
    }
}

impl<DB> DatabaseRef for SharedStateRef<'_, DB>
where
    State<DB>: RevmDatabase,
{
    type Error = <State<DB> as RevmDatabase>::Error;

    fn basic_ref(&self, address: Address) -> Result<Option<AccountInfo>, Self::Error> {
        let _guard = self.gate.lock().expect("state gate poisoned");
        unsafe { RevmDatabase::basic(&mut *self.state.0, address) }
    }

    fn code_by_hash_ref(&self, code_hash: B256) -> Result<Bytecode, Self::Error> {
        let _guard = self.gate.lock().expect("state gate poisoned");
        unsafe { RevmDatabase::code_by_hash(&mut *self.state.0, code_hash) }
    }

    fn storage_ref(&self, address: Address, index: U256) -> Result<U256, Self::Error> {
        let _guard = self.gate.lock().expect("state gate poisoned");
        unsafe { RevmDatabase::storage(&mut *self.state.0, address, index) }
    }

    fn block_hash_ref(&self, number: u64) -> Result<B256, Self::Error> {
        let _guard = self.gate.lock().expect("state gate poisoned");
        unsafe { RevmDatabase::block_hash(&mut *self.state.0, number) }
    }
}

fn shard_for_tx(sender: Address, tx_env: &TxEnv, special_contracts: &[Address]) -> u8 {
    let sender_last = sender.as_slice().last().copied().unwrap_or(0);
    match tx_env.kind {
        TxKind::Call(to) if special_contracts.iter().any(|addr| addr == &to) => sender_last % 4,
        _ => 4,
    }
}

impl<'a, DB, I> BlockExecutor for ShardedBlockExecutor<'a, DB, I>
where
    DB: reth_evm::Database + 'a,
    I: Inspector<EthEvmContext<&'a mut State<DB>>> + 'a,
{
    type Evm = <EthInnerExecutor<'a, DB, I> as BlockExecutor>::Evm;
    type Transaction = <EthInnerExecutor<'a, DB, I> as BlockExecutor>::Transaction;
    type Receipt = <EthInnerExecutor<'a, DB, I> as BlockExecutor>::Receipt;
    type Result = <EthInnerExecutor<'a, DB, I> as BlockExecutor>::Result;

    fn apply_pre_execution_changes(&mut self) -> Result<(), reth_evm::block::BlockExecutionError> {
        self.inner.apply_pre_execution_changes()
    }

    fn execute_transaction_with_commit_condition(
        &mut self,
        tx: impl reth_evm::block::ExecutableTx<Self>,
        f: impl FnOnce(
            &revm::context::result::ExecutionResult<<Self::Evm as alloy_evm::Evm>::HaltReason>,
        ) -> alloy_evm::block::CommitChanges,
    ) -> Result<Option<u64>, reth_evm::block::BlockExecutionError> {
        let (tx_env, recovered_tx) = tx.into_parts();
        self.inner.execute_transaction_with_commit_condition((tx_env, recovered_tx), f)
    }

    fn execute_transaction_without_commit(
        &mut self,
        tx: impl reth_evm::block::ExecutableTx<Self>,
    ) -> Result<Self::Result, reth_evm::block::BlockExecutionError> {
        let (tx_env, recovered_tx) = tx.into_parts();
        self.inner.execute_transaction_without_commit((tx_env, recovered_tx))
    }

    fn commit_transaction(
        &mut self,
        output: Self::Result,
    ) -> Result<u64, reth_evm::block::BlockExecutionError> {
        self.inner.commit_transaction(output)
    }

    fn finish(
        self,
    ) -> Result<
        (Self::Evm, reth_execution_types::BlockExecutionResult<Self::Receipt>),
        reth_evm::block::BlockExecutionError,
    > {
        let ShardedBlockExecutor {
            inner,
            receipts,
            gas_used,
            blob_gas_used,
            ..
        } = self;
        let used_batch = !receipts.is_empty();
        let (evm, result) = inner.finish()?;
        let receipts = if used_batch { receipts } else { result.receipts };
        let gas_used = if used_batch { gas_used } else { result.gas_used };
        let blob_gas_used = if used_batch { blob_gas_used } else { result.blob_gas_used };
        Ok((
            evm,
            reth_execution_types::BlockExecutionResult {
                receipts,
                requests: result.requests,
                gas_used,
                blob_gas_used,
            },
        ))
    }

    fn set_state_hook(&mut self, hook: Option<Box<dyn reth_evm::OnStateHook>>) {
        self.inner.set_state_hook(hook)
    }

    fn evm(&self) -> &Self::Evm {
        self.inner.evm()
    }

    fn evm_mut(&mut self) -> &mut Self::Evm {
        self.inner.evm_mut()
    }

    fn receipts(&self) -> &[Self::Receipt] {
        &self.receipts
    }
}

impl<'a, DB, I> BatchBlockExecutor for ShardedBlockExecutor<'a, DB, I>
where
    DB: reth_evm::Database + 'a,
    I: Inspector<EthEvmContext<&'a mut State<DB>>> + 'a,
{
    fn execute_batch<Tx, InnerTx>(
        &mut self,
        transactions: impl Iterator<Item = Tx>,
    ) -> Result<(), reth_evm::block::BlockExecutionError>
    where
        Tx: reth_evm::block::ExecutableTx<Self> + alloy_evm::RecoveredTx<InnerTx>,
        InnerTx: alloy_consensus::transaction::TxHashRef,
    {
        struct ShardTx {
            index: usize,
            env: TxEnv,
            tx: Recovered<TransactionSigned>,
            blob_gas_used: u64,
        }

        struct TxOutput<R> {
            index: usize,
            receipt: R,
            gas_used: u64,
            blob_gas_used: u64,
        }

        self.receipts.clear();
        self.gas_used = 0;
        self.blob_gas_used = 0;

        struct ShardResult<R> {
            index: usize,
            outputs: Vec<TxOutput<R>>,
            bundle: BundleState,
        }

        let mut shards: Vec<Vec<ShardTx>> =
            vec![Vec::new(), Vec::new(), Vec::new(), Vec::new(), Vec::new()];

        for (index, tx) in transactions.enumerate() {
            let (tx_env, recovered_tx) = tx.into_parts();
            let signer = *<_ as alloy_evm::RecoveredTx<TransactionSigned>>::signer(&recovered_tx);
            let tx = <_ as alloy_evm::RecoveredTx<TransactionSigned>>::tx(&recovered_tx).clone();
            let recovered_tx = Recovered::new_unchecked(tx, signer);
            let shard_id = shard_for_tx(signer, &tx_env, &self.special_contracts);
            let idx = if (shard_id as usize) < 5 { shard_id as usize } else { 4 };
            let blob_gas_used = <_ as alloy_evm::RecoveredTx<TransactionSigned>>::tx(&recovered_tx)
                .blob_gas_used()
                .unwrap_or_default();
            shards[idx].push(ShardTx { index, env: tx_env, tx: recovered_tx, blob_gas_used });
        }

        let factory = self.factory.clone();
        let ctx = self.ctx.clone();
        let evm_env = self.evm_env.clone();
        let mut parallel_shards = shards;
        let mut global_shard = parallel_shards.pop().unwrap_or_default();
        let mut shard_results: Vec<ShardResult<Self::Receipt>> = {
            let shared_db = SharedStateRef::new(&mut **self.inner.evm_mut().db_mut());
            parallel_shards
                .into_par_iter()
                .enumerate()
                .map(|(shard_index, mut shard_txs)| {
                    if shard_txs.is_empty() {
                        return Ok::<
                            Option<ShardResult<Self::Receipt>>,
                            reth_evm::block::BlockExecutionError,
                        >(None);
                    }

                    let shard_db = CacheDB::new(shared_db.clone());
                    let mut shard_state =
                        State::builder().with_database(shard_db).with_bundle_update().build();
                    let evm = factory.evm_factory().create_evm(&mut shard_state, evm_env.clone());
                    let mut executor = factory.create_executor(evm, ctx.clone());

                    let mut outputs = Vec::with_capacity(shard_txs.len());
                    for ShardTx { index, env, tx, blob_gas_used } in shard_txs.drain(..) {
                        let gas_used = executor
                            .execute_transaction_with_commit_condition((env, tx), |_| CommitChanges::Yes)?
                            .unwrap_or_default();
                        let receipt = executor.receipts().last().cloned().expect("receipt after commit");
                        outputs.push(TxOutput { index, receipt, gas_used, blob_gas_used });
                    }

                    let db = executor.evm_mut().db_mut();
                    db.merge_transitions(BundleRetention::Reverts);
                    let bundle = db.take_bundle();
                    Ok(Some(ShardResult { index: shard_index, outputs, bundle }))
                })
                .collect::<Result<Vec<_>, _>>()?
                .into_iter()
                .flatten()
                .collect()
        };

        shard_results.sort_by_key(|res| res.index);

        let mut all_outputs: Vec<TxOutput<Self::Receipt>> = Vec::new();
        for mut result in shard_results {
            all_outputs.extend(result.outputs.drain(..));
            let db = self.inner.evm_mut().db_mut();
            for (code_hash, bytecode) in &result.bundle.contracts {
                db.cache.contracts.insert(*code_hash, bytecode.clone());
            }
            for (addr, account) in &result.bundle.state {
                if account.status.is_not_modified() {
                    continue;
                }
                if account.was_destroyed() {
                    db.insert_not_existing(*addr);
                    continue;
                }
                let Some(info) = account.info.clone() else {
                    continue;
                };
                let storage: HashMap<_, _> =
                    account.storage.iter().map(|(key, slot)| (*key, slot.present_value)).collect();
                db.insert_account_with_storage(*addr, info, storage);
            }
            db.bundle_state.extend(result.bundle);
        }

        for ShardTx { index, env, tx, blob_gas_used } in global_shard.drain(..) {
            let gas_used = self
                .inner
                .execute_transaction_with_commit_condition((env, tx), |_| CommitChanges::Yes)?
                .unwrap_or_default();
            let receipt = self
                .inner
                .receipts()
                .last()
                .cloned()
                .expect("receipt after commit");
            all_outputs.push(TxOutput { index, receipt, gas_used, blob_gas_used });
        }

        all_outputs.sort_by_key(|output| output.index);

        let mut cumulative_gas_used = 0;
        let mut blob_gas_used_total: u64 = 0;
        self.receipts.reserve(all_outputs.len());
        for output in all_outputs {
            cumulative_gas_used += output.gas_used;
            blob_gas_used_total = blob_gas_used_total.saturating_add(output.blob_gas_used);
            let mut receipt = output.receipt;
            receipt.cumulative_gas_used = cumulative_gas_used;
            self.receipts.push(receipt);
        }
        self.gas_used = cumulative_gas_used;
        self.blob_gas_used = blob_gas_used_total;

        Ok(())
    }
}
