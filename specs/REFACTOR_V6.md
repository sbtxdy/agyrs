# agyrs v6 重构契约

> 基线提交：`07ddeebfb743`（工作区干净）
> 重构分支：`refactor/v6`
> 初始回滚点：`backup/refactor-v6-base`

## 1. 契约范围

v6 是破坏性大版本。每个阶段保持独立可回滚，先减少低收益兼容分支，再统一事实来源。除本文件明确退役的能力外，现有行为、安全门禁、权限检查、并发控制、进程树回收、缓存失效和失败恢复继续有效。

## 2. 保留能力与安全边界

保留搜索、源码读取、AST、静态分析、按需启动 LSP、CAS 原子编辑事务、检查点与回滚、验证、私有工作区索引、标准 `notify` 监听、基础后台作业、按字节偏移续读已保留日志、`ready.port` 归属检测、显式 `program + args` 原生执行、真实 Git Bash / PowerShell 7 / Python 执行、普通并行 `exec_batch`、双宿主 IPC、跨宿主缓存失效、Workspace Broker、`task_context` 和 `pack_context`。

以下边界不得因重构放宽：高危命令继续返回 `HOST_APPROVAL_REQUIRED`，Shell 不替换 stdout/stderr 凭据，写入继续遵守工作区根和只读目录策略，CAS 冲突不能盲重试，部分回滚或取消宽限期外落盘继续报告保守失效，进程树和 Job Object 归属继续校验，私有缓存和检查点继续写入 `PLUGIN_DATA` 外部目录。

## 3. 退役项、替代方案和迁移提示

| 退役能力 | 替代方案 | 提示等级 |
| --- | --- | --- |
| `AGYRS_INDEX_SHARED` / V3 共享磁盘索引 | 私有 V2 索引、文件指纹复核和失效通知 | 环境变量和配置项直接移除 |
| `AGYRS_NATIVE_WATCH` / 原生 IOCP 目录监听 | `notify` 监听与重扫恢复 | 环境变量和配置项直接移除 |
| `slim` 构建变体 | 完整语法构建 | 构建参数直接移除 |
| 热重载 Supervisor、`agyrs reload`、`--hot-reload*`、`AGYRS_HOT_RELOAD` | 同目录暂存并校验，先备份旧程序再切换，完成后启动新会话 | 子命令/动作保留 `retired` 提示，旧配置同步时主动剥离参数和变量 |
| 自由字符串 `direct_micro` 与词法猜测直启 | `command` 统一走真实 Shell，`program + args` 始终走显式原生路径 | 参数和环境开关按阶段移除 |
| `exec_batch` DAG、`after*`、`finally`、`mutex`、`reserve_output_bytes`、`resume_id` | 独立命令并发、`fail_fast`、独立结果和日志分页 | 旧参数从严格 Schema 移除。命令中的 `$OUT_*`、`$FILE_*` 仍由 Shell 解析，agyrs 不再注入值 |
| `job_write` 与 `job_start(interactive:true)` | 一次性 stdin、`job_start`、`job_wait`、`job_list`、`job_kill`、`log_read` | `job_write` 返回 `retired` 迁移提示，`job_start` 将 `interactive` 作为未知字段拒收 |
| `ready.text`、`abort_on_text`、`abort_on_error` | `wait_for_output`、普通退出等待、`ready.port` | 参数从严格 Schema 移除 |
| 独立 `repo_map` | `task_context + dep_graph + quick_outline` | 动作查表保留 `retired` 提示 |

工具级、动作级和子命令级退役使用短 `retired` 错误，并给出替代方案。参数级退役不保留业务层兼容分支，由 `additionalProperties: false` 的 Schema 统一拒收。

## 4. 接口和环境变量映射

- `exec`、`exec_batch`、`log_read` 共用最终 JSON-RPC wire 预算验收。内部展示仍可按工具选择内容和分页，但 `content` 的 JSON 二次转义、`structuredContent` 和 MCP 外层都计入同一上限。超出预算时优先保留 `content`，工具错误也省略 `structuredContent`。
- 筛选首屏和续页以实际交付内容计算游标。放不下游标时明确报告未完成。批次缩短输出前须保留日志。作业回执优先保留控制 ID，`job_list` 仅在 ID 也放不下时用同一连接的 `result_cursor` 续页。多作业等待可用 `by_input_order:true` 标示按输入顺序返回。
- 可写子目录不替代显式工作区根。跨宿主按已验证的精确根通知。Windows 仅改文件名大小写时，含 Broker 和回滚路径，语言服务先收到旧名删除，再收到新名创建。
- `program + args` 映射到显式原生执行，无法安全传递批处理参数时拒绝启动。`command` 映射到真实 Bash / PowerShell / Python。
- `AGYRS_INDEX_SHARED`、`AGYRS_NATIVE_WATCH`、`AGYRS_HOT_RELOAD` 及与退役功能绑定的透传项在对应阶段删除。`AGYRS_PLUGIN_DATA`、Shell 权限、工作区、输出和 LSP 相关设置按最终依赖保留。
- 同步脚本升级旧安装时必须剥离旧热重载参数和变量，不能静默覆盖用户 Hook、规则或宿主配置。

## 5. 阶段交付和回滚

每阶段单独提交前执行改动相关的 `l2` 和 `hygiene`。跨 crate 阶段执行 `l3 -WithE2e`、Antigravity 工作流和安装校验。阶段开始前保留对齐的本地 backup tag，不自动推送或开 PR。

阶段 0 回滚：恢复 `backup/refactor-v6-base`，删除本阶段新增的契约和基线产物。
阶段 1 回滚：恢复 `backup/refactor-v6-base`，只撤销 Shell wire 预算改动和阶段 1 测试。
后续阶段沿用 `backup/refactor-v6-p<阶段号>-<摘要>` 约定，并在进入跨 crate 修改前创建 tag。

## 6. 阶段 0 拍板：退役 `repo_map`

阶段 0 在 `D:\agyrs`、`--no-ipc`、`max-bytes 9800` 下静态运行三个主题样本。下表为当时的汇总。原始查询、补读参数和九个目标文件未随仓库保存，无法据此原样复跑该对照。

| 样本 | `task_context` 首批命中 | 补读后命中 | `repo_map` 首页命中 | 组合响应大小 | LSP 启动 |
| --- | ---: | ---: | ---: | ---: | ---: |
| Shell 输出 wire budget | 2/3 | 2/3 | 0/3 | 4,697 B vs 8,269 B | 0 vs 0 |
| 编辑事务与回滚 | 2/3 | 3/3 | 0/3 | 4,071 B vs 8,815 B | 0 vs 0 |
| 宿主工具注册、IPC、权限 | 2/3 | 2/3 | 0/3 | 4,376 B vs 9,139 B | 0 vs 0 |

合计按样本预先标注的三项目标文件计算，组合路径覆盖为 7/9，`repo_map` 首页为 0/9。组合响应约为 4.1–4.7 kB，`repo_map` 约为 8.3–9.1 kB。样本使用静态模式且 `--no-ipc`，因此只能确认当前任务覆盖和响应成本，不能据此推断 LSP 启动差异。这里的“命中”按首批结果和一次依赖/大纲补读计算，不宣称统计学显著性。

拍板结果：v6 删除独立 `repo_map`。阶段 8 直接删除实现、Schema、CLI 映射和文档，并在动作查表保留 `retired` 迁移提示。若新样本推翻覆盖结论，必须在删除前更新本节和 `NON_GOALS.md`。

## 7. 阶段 1 验收口径

- `exec`、`exec_batch`、`log_read` 的完整 JSON-RPC frame 均不超过 `HostProfile.inline_max_bytes`，包含引号、反斜杠、JSON 日志、Unicode、`content` 二次转义和 `structuredContent`。
- 仅因展示预算省略的内容，须能在日志有效期内凭 `log_id` 和返回的 `read_hint` 或分页游标续读。`log_read` 按字节偏移返回已保留的解码文本，不重新执行命令。采集不完整时须报告截断，不能仅凭游标为空判定日志完整。
- 批处理仍保持普通并发、`fail_fast` 和独立结果，代码工具的 `scan_complete` / `results_omitted` 以及编辑、验证回执保持既有行为。
- 重点检查：

  ```powershell
  cargo test -p agyrs-core --lib budget
  cargo test -p agyrs-shell --lib
  cargo test -p agyrs-mcp --lib
  node --test tests/unified/shell-output.mjs tests/unified/execution.mjs
  ```
