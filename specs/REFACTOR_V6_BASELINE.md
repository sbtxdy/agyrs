# v6 阶段 0 基线报告

记录时间：2026-12-19 16:39 UTC
基线提交：`07ddeebfb7433f976e1611c05639a4180090ce71`
基线分支：`main`（工作区干净，`origin/main` 前 88 个提交）
重构分支：`refactor/v6`
初始回滚点：`backup/refactor-v6-base`

## 样本对照与拍板

样本、命令、统计口径和限制见 [`REFACTOR_V6.md`](REFACTOR_V6.md) 第 6 节。结论是 v6 退役独立 `repo_map`，阶段 8 直接删除实现和 Schema，并保留动作级 `retired` 提示。

## 命令基线

### L3、E2E 和宿主

| 命令 | 结果 |
| --- | --- |
| `pwsh -File scripts/check.ps1 l3 -WithE2e -Compact` | 通过，16 steps，370.87 s，degraded=0，2 项环境跳过 |
| `node scripts/verify-antigravity.mjs --workflows` | 通过，batch_search/read_slices/apply_edits/exec_batch，41.435 s |
| `node scripts/verify-install.mjs` | 通过，unified v5.0.0，git `07ddeebf`，bundle `590dab4ab3df`，warnings=0。宿主启用、Hook 触发和事务归属为 offline unverified |

### Cargo

命令：`cargo test`
结果：退出码 1。其余测试通过，`agyrs-edits` 报告 338 passed、3 failed、0 ignored：

- `nested_edits...` 的 dry-run receipt 断言失败
- `directory_only_rollback` 的 session id 断言失败
- `workspace_and_session_id...` 的 checkpoint session id 断言失败

当前证据只表明失败集中在随机 session ID / receipt 文本断言附近，**根因未知**。需要保留失败测试完整输出、对应 journal receipt 和提交前后随机种子或 session 生成路径，才能归因。阶段 0 不改变这些测试。

### 统一与 Shell 黑盒测试

命令：`node --test tests/unified/*.mjs tests/shell-blackbox/*.mjs`
结果：退出码 1，170 tests 中 168 pass、2 fail：

- `tests/unified/edits.mjs:572`：`record and verify-delta...` 收到 `no_baseline`，预期 `first_run`
- `tests/unified/profiles.mjs:359`：转义结果缺少 `[resume slice:`，实际为 `[dense.rs truncated ...] [resume request: ...]`

这两项是基线已有失败，当前**根因未知**，尚未以阶段 0 或阶段 1 改动解释。需要隔离复跑、保存完整宿主日志和对应响应 JSON 才能判定是否为环境状态或回归。

### Schema 与环境

命令：`agyrs schema --manifest`
结果：退出码 0。当前工具清单 18 项，完整语法构建，inline 上限为 generic 9800、Antigravity 10200、Codex 16384。默认统一 Shell 工具为 `exec`、`exec_batch`、`log_read`。完整 JSON 输出以命令原文为准，本报告不复制大段 Schema。

基线进程没有 `AGYRS_*` 或 `PLUGIN_DATA` 环境变量。源码清单包含 Shell、IPC、LSP、索引、工作区、宿主、输出和插件数据相关变量，阶段 9 再按退役结论清理。

## 阶段 1 追加验收

记录时间：2026-12-19 18:13 UTC。Shell wire fitting 已接入 `exec`、`exec_batch` 和 `log_read`，预算包含 content 文本的二次 JSON 转义、可选 `structuredContent` 副本和 MCP 外层。分页拟合会把最终 cursor/read_hint 一并计入，避免密集转义页面发生 offset 跳跃。结果如下：

| 命令 | 结果 |
| --- | --- |
| `cargo test -p agyrs-core --lib budget` | 通过，17 passed |
| `cargo test -p agyrs-shell --lib mcp::responses` | 通过，8 passed |
| `cargo test -p agyrs-shell --lib screen_fit` | 通过，4 passed |
| `cargo test -p agyrs-shell --lib session::batch::native_tests` | 通过，15 passed |
| `cargo test -p agyrs-shell --lib session::service::tests::real_git_bash_exec_batch_concurrency_fail_fast_and_omit_passing` | 通过，1 passed |
| `cargo test -p agyrs-shell --lib` | 703 passed、3 failed。失败为 handoff/concurrency 计时抖动，目标测试单独重跑通过 |
| `cargo test -p agyrs-mcp --lib` | 317 passed、2 failed。失败为基线已有 session/IPC 状态断言 |
| `node --test tests/unified/execution.mjs` | 通过，24 passed |
| `node --test tests/unified/profiles.mjs`（Codex wire 重点用例） | 通过，2 passed |
| `node --test tests/unified/shell-output.mjs` | 通过，59 passed。覆盖 1 KiB、4 KiB、dense escaping、cursor/replay 和完整 JSON-RPC frame 上限 |

Shell 黑盒用例对最终 frame 使用 `JSON.stringify({jsonrpc,id,result})` 计数，并在 1 KiB、4 KiB 和 dense escaping 场景断言不超过上限。严格 wire cap 下，过大的初始 preview 通过 `log_id` 从 offset 0 的 `log_read` 续读恢复原文，`read_hint` 和 cursor 继续保留。完整工作区测试仍保留阶段 0 中记录的两项既有失败。
