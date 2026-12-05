# AGENTS.md — agyrs 工程导航

> 动手前先核对下方自动化边界与 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)；禁止编写违背 Non-Goals 的实现或重复造轮子。

## 1. 协作与熔断

- **决策边界**：工程细节自主推进；遇功能取舍、数据/安全风险或外部阻塞时暂停，给 **2–3 方案及推荐项**。
- **大小改**：小改直改并跑 L1/L2；大改（新功能、跨 crate 契约、Schema/预算、FFI、并发锁/缓存、Non-Goals）先核对 [`specs/NON_GOALS.md`](specs/NON_GOALS.md) 与影响面后再实施，并跑 L3 与独立审查。
- **分支与熔断**：大改走独立分支分步提交，合回 `main` 前打 `backup/` tag，**绝不自动推送**；排错 **3 次熔断**（2 次失败转只读，3 次停手给 2 选项），大重构 **2 轮熔断**。

## 2. 自动化守卫与边界

- **静态架构与卫生**：[`scripts/check-hygiene.mjs`](scripts/check-hygiene.mjs) 与 [`crates/agyrs-shell/tests/architecture.rs`](crates/agyrs-shell/tests/architecture.rs)（依赖分层、模块无环 / 7 层 DAG、`unsafe_code = "forbid"`、代码卫生、UTF-8/LF、文档与限额防漂移）。
- **契约与预算**：[`crates/agyrs-shell/tests/contract_snapshot.rs`](crates/agyrs-shell/tests/contract_snapshot.rs)、`agyrs-mcp::contract_tests` 与 [`scripts/prefix-budget.mjs`](scripts/prefix-budget.mjs)（Schema/CLI 白名单、版本锁步、内联工具契约与 Turn-0 前缀预算）。
- **人工边界与取舍**：所有无法由自动化守卫推导的故意不变量与 Non-Goals 统一沉淀在 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)。

## 3. 校验与同步

- **L1/L2**：`pwsh -File scripts/check.ps1 l1|l2 <crate>` ｜ **巡检**：`node scripts/check-hygiene.mjs`
- **L3 终检**：`pwsh -File scripts/check.ps1 l3 -WithE2e`（Unix `bash scripts/check.sh l3 --e2e`）
- **本机同步**：`pwsh -File scripts/sync-plugin.ps1`（`-SkipShell` 纯代码）｜ Unix `bash scripts/install-plugin.sh`
