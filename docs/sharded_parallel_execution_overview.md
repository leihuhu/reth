# Reth 当前并行执行方案说明（Sharded EVM）

## 1. 目标

当前方案在保持 Reth 原有执行语义的前提下，引入“4 个并行分片 + 1 个全局分片”的交易执行路径：

- Shard 0-3：执行命中特殊合约的交易，并行执行。
- Shard 4（Global）：执行其他普通交易，在并行分片完成并合并状态后串行执行。

该方案的核心目标是提升特殊合约路径的吞吐，同时保证最终收据顺序、累计 gas 与状态提交结果可确定、可复现。

## 2. 关键组件

### 2.1 ShardedEvmConfig

- 在 `EthEvmConfig` 基础上封装分片执行能力。
- 通过 `with_special_contracts` 注入特殊合约地址列表。
- 对外保持与 `ConfigureEvm`/`ConfigureEngineEvm` 一致的接口行为。

### 2.2 ShardedBlockExecutorFactory

- 替换默认 `BlockExecutorFactory`，统一创建 `ShardedBlockExecutor`。
- 在创建时缓存 `EvmEnv`（`cfg_env` + `block_env`），供并行分片构建局部 EVM 使用。

### 2.3 ShardedBlockExecutor

- 实现 `BlockExecutor` 与 `BatchBlockExecutor`。
- 在 `execute_batch` 中负责：
  - 交易分组与路由
  - 分片并行执行
  - 分片状态合并
  - Global 分片串行执行
  - 收据重排与累计 gas 回填

### 2.4 SharedStateRef

- 作为并行分片的共享只读底层状态访问适配层。
- 内部通过门控互斥访问主状态读取接口，供各分片 `CacheDB` 读取基础状态。
- 分片写入始终落在各自 `CacheDB/State`，避免并发写冲突。

## 3. 路由规则

交易路由由 `shard_for_tx` 决定：

- 若 `tx_env.kind` 为 `Call(to)` 且 `to` 在特殊合约列表中：
  - 使用 `sender` 最后一字节 `mod 4`，路由到 Shard 0-3。
- 否则路由到 Shard 4。

该策略使特殊合约交易被稳定分配到四个并行分片，普通交易保持全局串行路径。

## 4. 执行流程

`execute_batch` 的主流程如下：

1. **Grouping**  
   遍历区块交易，提取 `TxEnv + Recovered<TransactionSigned>`，按路由规则写入 5 个分片队列。

2. **Parallel Execute (Shard 0-3)**  
   - 使用 rayon 对 0-3 分片并行迭代。  
   - 每个分片创建独立 `CacheDB + State` 与局部 executor。  
   - 分片内交易串行执行，并收集：
     - `receipt`
     - `gas_used`
     - `blob_gas_used`
   - 执行完后提取该分片 `BundleState`。

3. **Bundle Merge（确定性顺序）**  
   - 按分片索引顺序合并 0-3 的 `BundleState` 到主状态。  
   - 合并合约代码、账户和存储变更，并扩展主 `bundle_state`。

4. **Global Execute (Shard 4)**  
   在已合并并行变更的主状态上串行执行普通交易。

5. **Receipt Reorder + Gas Finalize**  
   - 汇总所有输出后按原交易 index 排序。  
   - 重新计算并写回 `cumulative_gas_used`。  
   - 统计全块 `gas_used` 与 `blob_gas_used`。

## 5. 正确性约束

- **执行顺序可还原**：最终收据按原始交易索引排序，保证对外输出顺序一致。
- **累计 gas 一致**：基于重排后的全量输出重新累计 `cumulative_gas_used`。
- **状态提交可确定**：并行分片结果按固定分片顺序合并，避免非确定提交顺序。
- **隔离写路径**：并行阶段仅写各自分片内存态，主状态仅在合并阶段更新。

## 6. 当前状态与验证

- `cargo check -p reth-evm-ethereum` 已通过且零 warning。
- 架构对比图 `reth_architecture_sharded.svg` 已与实现同步：
  - “0-3 并行 + 4 串行”
  - `SharedStateRef + CacheDB`
  - “Bundle 顺序合并 + 按索引重排”

## 7. 已知边界

- 当前并行设计针对“特殊合约交易”路径优化，普通交易仍保持全局串行执行。
- 分片并行的冲突规避依赖路由策略与业务侧 slot 访问约束，默认不做跨分片写冲突回滚调度。
