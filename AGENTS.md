# AGENTS.md — agyrs 工程导航

> 改动公共行为、跨 crate 契约、FFI/IOCP、并发锁/缓存、`PLUGIN_DATA`、Hook、`direct_spawn`/`.cmd`、`HOST_APPROVAL_REQUIRED`、懒启 LSP 或新增功能前，先核对 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)；禁止编写违背 Non-Goals 的实现。

> 阶段 0/1 v6 重构、Shell wire 预算或 `repo_map` 退役工作，还需先读 [`specs/REFACTOR_V6.md`](specs/REFACTOR_V6.md) 和 [`specs/REFACTOR_V6_BASELINE.md`](specs/REFACTOR_V6_BASELINE.md)。

## 从任务找代码

- 支持 `cwd` 的工具始终传当前项目的绝对路径，即使只看到一个工作区。`analyze` 加 `{"action":"task_context"}` 看模块职责、入口、依赖和测试。有具体任务直接加 `query`，如 `"缓存失效"`，看候选实现、约束与建议验证范围。
- 改动前预判影响时，用 `symbol` 代替 `query`，重名时加 `def_file`。区分直接调用方、共用内部实现的其他入口与测试调用方。读定义用 `inspect`。当前宿主未加载新版时，可用本地构建的 `agyrs analyze task_context --symbol WorkspaceEngine::invalidate_paths --def-file crates/agyrs-core/src/workspace/mod.rs --no-ipc`。
- 同一任务复查把 `view_rev` 传给 `since_rev`，不作编辑版本。重复读符号或行段用 `read_slices` 顶层 `dedup:true`，缺原文时省略；不与单文件 `since_rev` 混用。

| 要找的内容 | 从这里开始 | 验证范围 |
| --- | --- | --- |
| 模块地图、任务排序、修改影响 | `crates/agyrs-analyze/src/task_context.rs` → `task_context/overview.rs`、`rank.rs`、`impact.rs` | `agyrs-analyze` |
| 源码复读、版本与去重 | `crates/agyrs-outline/src/slices/` → `history.rs`、`render.rs` | `agyrs-outline` |
| 符号排序、测试路径判定 | `crates/agyrs-search/src/scan/symbol.rs`、`crates/agyrs-core/src/lang.rs` | `agyrs-search`、`agyrs-core` |
| MCP 参数与 CLI 参数 | `crates/agyrs-mcp/src/tools.rs`、`crates/agyrs-mcp/src/cli/` | `agyrs-mcp` 的 `contract_tests` |
| 事务与验证失败回滚 | `crates/agyrs-edits/src/lib.rs` → `render/inline_verify.rs` | `agyrs-edits` 的 `src/tests/transactions.rs` |
| 日志分页与续读 | `crates/agyrs-shell/src/jobs/read.rs` → `read_pages.rs` | `agyrs-shell` 的 `jobs/read_tests.rs` |

## 协作与熔断

- **决策边界**：工程细节自主推进；遇功能取舍、数据/安全风险或外部阻塞时暂停，给 2–3 方案及推荐项。
- **大改**：涉及跨 crate 行为契约、写入/执行权限、事务或并发一致性时，交付前跑 L3 与独立审查。授权后用独立分支分步提交、合回 `main` 前打 `backup/` tag，**绝不自动推送**。
- **熔断**：同一假设连续失败 2 次转只读，3 次停手给 2 个选项。仅在新证据推翻原假设后重新计数；换命令或参数不算新证据。大重构 **2 轮熔断**。
- **精简与稳定期**：暂停新增独立 MCP 工具、扩展虚拟 Shell 和引入底层实验。冻结 DAG、交互作业等高级能力的功能扩张。允许修复、兼容维护、测试和精简。实验去留及解冻条件见 [技术取舍第 4 节](specs/NON_GOALS.md)。
- **工具评审**：解冻后新增工具前先说明既有工具或 `analyze` 动作为何不能复用。按宿主核对常驻集合、Schema 预算和权限，不通过抬高前缀上限容纳新工具。

## 校验与同步

- **迭代**：`pwsh -File scripts/check.ps1 fast <crate> -Compact` 只跑单元测试，不代替日常检查或终检。
- **日常**：`pwsh -File scripts/check.ps1 l1|l2 <crate> -Compact` ｜ `pwsh -File scripts/check.ps1 hygiene -Compact`
- **终检**：`pwsh -File scripts/check.ps1 l3 -WithE2e -Compact`（快速演练加 `-E2eProfile drill`，全工具加 `-StrictTools`）
- **实机宿主**：`node scripts/verify-antigravity.mjs --workflows`（或 `--oracle output-oracle.json`）｜ `node scripts/verify-install.mjs`
- **同步** 用户说“同步插件”时运行 `pwsh -File scripts/sync-plugin.ps1`，一次构建，安装并校验 Antigravity 和 Codex。仅在指定单端时加 `-HostTarget Antigravity` 或 `-HostTarget Codex`。`-SkipShell` 仅装 Antigravity 纯代码版。`-Verify` 只核对两端。维护 `plugin/`、`codex/` 和共用 `skills/`，不要手改生成的市场包。
