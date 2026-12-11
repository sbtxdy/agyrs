# AGENTS.md — agyrs 工程导航

> 改动公共行为、跨 crate 契约、FFI/IOCP、并发锁/缓存、`PLUGIN_DATA`、Hook、`direct_spawn`/`.cmd`、`HOST_APPROVAL_REQUIRED`、懒启 LSP 或新增功能前，先核对 [`specs/NON_GOALS.md`](specs/NON_GOALS.md)；禁止编写违背 Non-Goals 的实现。

## 协作与熔断

- **决策边界**：工程细节自主推进；遇功能取舍、数据/安全风险或外部阻塞时暂停，给 2–3 方案及推荐项。
- **分支与安全**：大改走独立分支分步提交、合回 `main` 前打 `backup/` tag，**绝不自动推送**；大改交付前跑 L3 与独立审查。
- **熔断**：同一根因排错 **3 次熔断**（2 次失败转只读，3 次停手给 2 选项）；大重构 **2 轮熔断**。

## 校验与同步

- **日常**：`pwsh -File scripts/check.ps1 l1|l2 <crate> -Compact` ｜ `pwsh -File scripts/check.ps1 hygiene -Compact`
- **终检**：`pwsh -File scripts/check.ps1 l3 -WithE2e -Compact`（快速演练加 `-E2eProfile drill`，全工具加 `-StrictTools`）
- **实机宿主**：`node scripts/verify-antigravity.mjs --workflows`（或 `--oracle`）｜ `node scripts/verify-install.mjs`
- **同步**：`pwsh -File scripts/sync-plugin.ps1`（`-SkipShell` 纯代码）
