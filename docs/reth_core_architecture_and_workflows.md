# Reth 核心架构与工作流详解

本文档基于 Reth (Rust Ethereum) 客户端的核心架构，深入解析其分层设计、关键组件功能及核心工作流程。Reth 的设计哲学强调模块化、高性能和易于扩展，特别是在执行层和状态管理方面进行了大量优化。

## 1. 架构概览 (Architecture Overview)

Reth 客户端整体可划分为四个核心层级，自上而下分别为：

1.  **外部接口层 (Interface Layer)**: 处理网络通信与外部请求。
2.  **核心协调层 (Core Coordination Layer)**: 管理区块链状态、交易池及共识交互。
3.  **执行核心层 (Execution Core Layer)**: 负责 EVM 执行、区块验证与构建。
4.  **存储层 (Storage Layer)**: 提供高性能的数据持久化与状态访问。

---

## 2. 组件详解 (Component Details)

### 2.1 外部接口层 (Interface Layer)

*   **P2P Network (网络层)**
    *   **Discv5**: 节点发现协议，用于寻找网络中的对等节点。
    *   **RLPx / ETH68**: 加密传输协议，负责区块、交易和状态数据的广播与同步。
    *   **功能**: 接收来自网络的广播交易（New Pooled Transaction Hashes）和新区块（New Block）。

*   **RPC Interface (RPC 接口)**
    *   **Eth API**: 处理用户请求，如 `eth_sendRawTransaction` (发送交易) 和 `eth_call` (模拟调用)。
    *   **Engine API**: 专供共识层（Consensus Layer, CL）调用的接口，如 `engine_forkchoiceUpdated` (更新分叉选择) 和 `engine_newPayload` (验证新载荷)。

### 2.2 核心协调层 (Core Coordination Layer)

*   **Transaction Pool (交易池 TxPool)**
    *   **职责**: 维护未打包的交易。
    *   **子池**:
        *   `Pending`: nonce 连续，余额充足，可立即打包。
        *   `Queued`: nonce 不连续（未来交易），暂时挂起。
        *   `Blob`: 包含 EIP-4844 Blob 数据的交易。
    *   **排序**: 根据 Gas Price 和 Nonce 对交易进行优先级排序，供 PayloadBuilder 提取。

*   **PayloadBuilder (区块构建器)**
    *   **职责**: 作为矿工/验证者，生产新的候选区块。
    *   **触发**: 接收到 CL 的 `engine_forkchoiceUpdated` 请求，且包含 `payloadAttributes`（此时节点被选为出块者）。
    *   **流程**:
        1.  从 TxPool 获取最佳交易迭代器。
        2.  初始化 EVM 环境（BlockEnv）。
        3.  逐笔模拟执行交易，计算累计 Gas。
        4.  生成区块头、状态根和收据根，封装为 `ExecutionPayload`。

*   **Blockchain Tree (区块链树)**
    *   **职责**: 管理“中观”状态，即已经验证通过但尚未最终持久化（Finalized）的区块。
    *   **特性**:
        *   **分叉管理**: 在内存中维护多条分叉链，支持快速切换（Reorg）。
        *   **缓冲状态**: 维护 `BundleState`（内存状态变更），在区块确认前不写入数据库。
        *   **规范链确认**: 当收到 CL 的 Finalized 信号后，通知存储层持久化数据。

### 2.3 执行核心层 (Execution Core Layer)

*   **EVM (revm)**
    *   Reth 使用 `revm` 作为其 EVM 实现，以极致性能著称。
    *   **Interpreter (解释器)**: 解析 EVM 字节码，执行 `PUSH`, `ADD`, `SSTORE` 等指令。
    *   **State Interface**: 定义 EVM 与状态交互的接口（`StateAccess`），支持从内存缓存或数据库读取数据。
    *   **JournaledState**: 在交易执行过程中，所有的状态修改（余额变动、存储槽更新、自毁）首先记录在内存日志中。只有交易成功，日志才会合并；若交易回滚（Revert），日志丢弃。

*   **Staged Sync Pipeline (分段同步管道)**
    *   **职责**: 负责节点启动时的初始同步（Initial Sync）或长距离追赶。
    *   **机制**: 将同步过程拆分为多个串行阶段（Stages）：
        *   `Header`: 下载区块头。
        *   `Body`: 下载区块体。
        *   `SenderRecovery`: 并行恢复交易发送者地址（CPU 密集型）。
        *   `Execution`: 批量执行交易，生成状态变更。
        *   `Merkle`: 计算状态树哈希。
        *   `History`: 生成索引。

### 2.4 存储层 (Storage Layer)

*   **MDBX (Embedded DB)**
    *   高性能嵌入式键值数据库，存储规范链的最终状态。
    *   **Tables**: 存储 `PlainAccountState`（账户余额/Nonce）、`PlainStorageState`（合约存储）、`Headers`、`Transactions` 等。

*   **State Provider**
    *   **抽象层**: 为 EVM 提供统一的状态读取接口。
    *   **层级查找**: 优先查找内存中的 `BundleState` (Blockchain Tree)，未命中则查找数据库 (MDBX)。

---

## 3. 核心工作流程详解 (Core Workflows)

### 3.1 交易处理与区块构建流程 (Block Building Flow)

当节点作为验证者被选为出块人时，执行以下流程：

1.  **接收指令**: 共识层发送 `engine_forkchoiceUpdatedV3`，带有 `payloadAttributes`（包含时间戳、随机数、Fee Recipient 等）。
2.  **启动作业**: `PayloadBuilder` 启动一个新的构建作业（Job）。
3.  **准备环境**: 基于父区块头和 `payloadAttributes` 配置 EVM 的 `BlockEnv`。
4.  **交易选取**:
    *   从 `TxPool` 获取 `BestTransactions` 迭代器（按小费高低排序）。
5.  **模拟执行 (Execution Loop)**:
    *   **Loop**:
        *   取出一笔交易。
        *   加载相关账户状态（Load State）。
        *   执行交易（Transact）。
        *   **检查**: 是否超过 Block Gas Limit？是否 blob 数量超标？
        *   **成功**: 更新累计 Gas，将状态变更写入内存 `Bundle`，保留交易。
        *   **失败**: 丢弃交易及其状态变更。
6.  **封装 (Sealing)**:
    *   所有交易执行完毕或 Gas 填满。
    *   计算状态根（State Root）和收据根（Receipts Root）。
    *   构建 `ExecutionPayload` 并返回给共识层。

### 3.2 区块验证与接收流程 (Block Validation Flow)

当节点从网络收到一个新区块（通过 P2P 或 Engine API）时：

1.  **接收**: `Engine API` 收到 `engine_newPayloadV3`。
2.  **初步校验**: 验证区块格式、Hash 是否正确、父区块是否存在。
3.  **执行验证 (Execution)**:
    *   将区块交给 `Blockchain Tree`。
    *   调用 `BlockExecutor` 重放区块中的所有交易。
    *   **对比**: 执行后生成的 State Root 和 Receipts Root 必须与区块头中的 Root 完全一致。
    *   如果不一致，标记区块为 `INVALID`。
4.  **上树 (Insert to Tree)**:
    *   验证通过后，将区块及其生成的 `BundleState`（内存状态）插入 Blockchain Tree。
    *   此时状态**尚未**写入数据库，仅驻留在内存中等待规范化。

### 3.3 状态持久化流程 (Persistence Flow)

为了防止内存无限膨胀并保存历史：

1.  **触发**: 当规范链的长度增长超过 `persistence_threshold`（例如 64 个区块）。
2.  **后台任务**: `PersistenceService` 启动后台写入任务。
3.  **写入**:
    *   将最老的规范区块从 Blockchain Tree 内存中移出。
    *   将 `BundleState` 中的变更应用到 MDBX 数据库（更新账户和存储）。
    *   将区块头、交易体、收据写入静态文件（Static Files）。
4.  **修剪**: 移除已持久化的内存数据，释放资源。
